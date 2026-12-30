use chrono::{DateTime, Datelike, SubsecRound, TimeDelta, Utc};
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
    let number = match parent {
        Some(_) => None,
        None => Some(crate::api::tests::next_task_number(project).await),
    };
    db::sql(
        "INSERT INTO tasks
        (project_id, number, parent_id, position, title, brief, status, started_at, ended_at, merged_at,
         attention_reason, attention_since, created_at, updated_at)
        VALUES (?1, ?9,
                ?2, CASE WHEN ?2 IS NOT NULL THEN 1 END, 'test', 'test', ?3, ?4, ?5, ?6,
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
    .bind(number)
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
    let url = format!("https://github.com/o/r/pull/{number}");
    let commit = "a".repeat(40);
    db::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(task)
    .bind(json!({"number": number, "url": url, "commit": commit}).to_string())
    .bind(db::ts(at))
    .statement()
    .await
    .unwrap();
    db::sql(
        "INSERT INTO task_published_revisions (task_id, commit_sha, pr_number, pr_url, published_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .unwrap()
    .bind(task)
    .bind(commit)
    .bind(i64::try_from(number).unwrap())
    .bind(url)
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

/// The first conclusive CI result on `task`'s pull request.
async fn first_ci(task: i64, project: i64, outcome: &str) {
    db::sql(
        "INSERT INTO task_first_ci (task_id, project_id, pull_request, head_sha, outcome, recorded_at)
         VALUES (?1, ?2, 1, 'head', ?3, ?4)",
    )
    .unwrap()
    .bind(task)
    .bind(project)
    .bind(outcome)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// A succeeded operator `command` on `task` at `at`, as the Activity log records it.
async fn operator(task: i64, command: &str, at: DateTime<Utc>) {
    db::sql(
        "INSERT INTO activities (request_id, command, method, path, status, http_status, target_type, target_id,
                                 created_at)
         VALUES ('r', ?2, 'POST', '/api/v1/tasks/' || ?1, 'succeeded', 202, 'task', CAST(?1 AS TEXT), ?3)",
    )
    .unwrap()
    .bind(task)
    .bind(command)
    .bind(db::ts(at))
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
        "wait_time_ms": null, "unblocked_queue_wait_ms": null, "blocked_by_wait_ms": null,
        "lead_time_ms": null, "delivery_time_ms": null, "deploy_wait_ms": null,
        "pr_merge_wait_ms": null, "pr_review_wait_ms": null, "pr_ready_to_enqueue_ms": null,
        "pr_queue_wait_ms": null, "pr_first_pass": null, "wasted_share": null, "review_rounds": null,
        "checks_reruns": null, "stuck_prs": null, "touchless_share": null,
        "failed_deploys": 0, "settled_deploys": 0, "failed_deploy_share": null,
        "maintenance_tasks": 0, "maintenance_share": null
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
async fn tasks_insights_report_conn_tiles_trends_and_breakdowns(app: Application) {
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

    enable_tasks(&s).await;
    assert!(tool_names(&s).await.iter().any(|name| name == TOOL));
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let idle = project(&s, "idle").await;
    let empty = report(&s, &format!("period=24h&project_id={idle}")).await;
    let mut empty_current = empty_summary();
    empty_current["stuck_prs"] = json!(0);
    assert_eq!(empty["current"], empty_current);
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
    // Merged on the first pass with nothing touching it: two reviewed subtasks with three verdicts, a PR opened a
    // minute before the merge, and green first CI.
    let first = task(
        alpha,
        None,
        "completed",
        Some(at(-90)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    ready(first, at(-110)).await;
    published(first, 1, at(-60)).await;
    first_ci(first, alpha, "passed").await;
    // Before it was ready, an operator verb does not touch it.
    operator(first, "task:start", at(-120)).await;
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
    // Merged after a feedback fixup whose agent's tokens went to waste, with no publication time, and touched by an
    // operator once it was ready.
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
    published(fixed, 2, at(-60)).await;
    first_ci(fixed, alpha, "passed").await;
    operator(fixed, "task:request-changes", at(-200)).await;
    agent(
        fixed,
        fixed,
        "implementer",
        "claude-opus-5-5",
        Usage::Complete(2000),
    )
    .await;
    agent(
        fixed,
        fix,
        "implementer",
        "claude-opus-5-5",
        Usage::Complete(400),
    )
    .await;
    receipts(fixed, &[(fixed, "review", end)]).await;
    // Failed: every token is wasted. Its attention flag closed when it ended.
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
    // Open and stuck on red CI: no row, only in the open snapshot.
    let red = task(
        alpha,
        None,
        "waiting_for_review",
        Some(at(-60)),
        None,
        None,
        Some("check_failed"),
    )
    .await;
    published(red, 3, at(-50)).await;
    db::sql(
        "INSERT INTO task_pull_state (project_id, pull_request, failed_sha, failed_check, failed_at)
         VALUES (?1, 3, 'head', 'test', ?2)",
    )
    .unwrap()
    .bind(alpha)
    .bind(db::ts(at(-40)))
    .statement()
    .await
    .unwrap();
    // In the backlog: not open work yet.
    task(alpha, None, "backlog", Some(at(-60)), None, None, None).await;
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
    first_ci(earlier, alpha, "passed").await;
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
    // Tokens: 1000 + 500 + 2000 + 400 + 600 complete tokens; the open task's partial usage is unknown. Waste: the
    // failed task's 600 and the fixup agent's 400. First pass: `first` has 1 revision and no changes requested,
    // `fixed` has a `review:1` fixup, and the open merge has no PR recorded. Touchless: of the two ready tasks, the
    // one an operator touched after it was ready is not.
    assert_eq!(
        data["current"],
        json!({
            "tasks": 6, "completed": 3, "merged": 3, "tokens": 4500,
            "tokens_per_merged_pr": 2250,
            "unblocked_queue_wait_ms": null, "blocked_by_wait_ms": null,
            "wait_time_ms": 20_000, "lead_time_ms": 110_000, "delivery_time_ms": 60_000, "deploy_wait_ms": null,
            "pr_merge_wait_ms": 60_000,
            "pr_review_wait_ms": null, "pr_ready_to_enqueue_ms": null, "pr_queue_wait_ms": null,
            "pr_first_pass": 0.5,
            "wasted_share": 1000.0 / 4500.0,
            "review_rounds": 4.0 / 3.0,
            "checks_reruns": 0.0,
            "stuck_prs": 0,
            "touchless_share": 0.5,
            "failed_deploys": 0, "settled_deploys": 0, "failed_deploy_share": null,
            "maintenance_tasks": 0, "maintenance_share": 0.0
        })
    );
    assert_eq!(
        data["previous"],
        json!({
            "tasks": 1, "completed": 1, "merged": 1, "tokens": 800, "tokens_per_merged_pr": 800,
            "unblocked_queue_wait_ms": null, "blocked_by_wait_ms": null,
            "wait_time_ms": 50_000, "lead_time_ms": 200_000, "delivery_time_ms": 150_000, "deploy_wait_ms": null,
            "pr_merge_wait_ms": null, "pr_review_wait_ms": null, "pr_ready_to_enqueue_ms": null, "pr_queue_wait_ms": null,
            "pr_first_pass": null, "wasted_share": 0.0, "review_rounds": null,
            "checks_reruns": 0.0, "stuck_prs": null,
            "touchless_share": 1.0,
            "failed_deploys": 0, "settled_deploys": 0, "failed_deploy_share": null,
            "maintenance_tasks": 0, "maintenance_share": 0.0
        })
    );
    assert_eq!(
        data["breakdowns"]["model"],
        json!([
            {"key": "", "label": "Unknown", "tasks": 2, "completed": 1, "merged": 0, "tokens_per_merged_pr": null,
             "wait_time_ms": null, "lead_time_ms": null, "delivery_time_ms": 60_000, "checks_reruns": null,
             "yield": 0.0, "touchless_share": null},
            {"key": "claude-opus-5-5", "label": "claude-opus-5-5", "tasks": 1, "completed": 1, "merged": 1,
             "tokens_per_merged_pr": 2400, "wait_time_ms": 50_000, "lead_time_ms": 300_000,
             "delivery_time_ms": 250_000, "checks_reruns": 0.0, "yield": 1.0, "touchless_share": 0.0},
            {"key": "gpt-6.2-sol", "label": "gpt-6.2-sol", "tasks": 3, "completed": 1, "merged": 2,
             "tokens_per_merged_pr": 2100, "wait_time_ms": 20_000, "lead_time_ms": 110_000,
             "delivery_time_ms": 60_000, "checks_reruns": 0.0, "yield": 2.0 / 3.0, "touchless_share": 1.0}
        ])
    );
    // Open now: the merged task still waiting and the red one; the backlog and ended tasks are not.
    let open = &data["open"];
    assert_eq!(open["total"], 2);
    assert_eq!(open["by_status"], json!({"waiting_for_review": 2}));
    assert_eq!(open["stuck_count"], 1);
    assert_eq!(open["stuck_by_reason"], json!({"check_failed": 1}));
    let age = open["median_age_ms_by_status"]["waiting_for_review"]
        .as_i64()
        .unwrap();
    assert!((7_260_000..7_260_000 + 600_000).contains(&age), "{age}");
    let oldest = &open["oldest_red_pr"];
    assert_eq!(
        (
            &oldest["task_id"],
            &oldest["project_id"],
            &oldest["pull_request"],
            &oldest["failed_check"]
        ),
        (&json!(red), &json!(alpha), &json!(3), &json!("test"))
    );
    assert_eq!(oldest["failed_at"], db::ts(at(-40)));
    let age = oldest["age_ms"].as_i64().unwrap();
    assert!((7_240_000..7_240_000 + 600_000).contains(&age), "{age}");
    // Flags raised in the window: only the open red task's is still active; the failed and the cancelled task's
    // closed when they ended.
    assert_eq!(
        data["attention_causes"],
        json!({
            "active": {"check_failed": 1},
            "cleared": {"check_failed": 1, "turn_failed": 1},
            "total": {"check_failed": 2, "turn_failed": 1}
        })
    );
    let hourly = &data["hourly"];
    assert_eq!(hourly.as_array().unwrap().len(), 24);
    assert_eq!(hourly[0]["hour"], hour(from));
    let mut current = data["current"].clone();
    current["hour"] = json!(hour(end));
    current["stuck_prs"] = Value::Null;
    let (found, others) = bucket(hourly, "hour", &hour(end));
    assert_eq!(found, &current);
    assert_eq!(others, 0);
    assert_eq!(data["daily"], json!([]));
    // Whole weeks from Monday 00:00 UTC, the current one last.
    let weekly = data["weekly"].as_array().unwrap();
    assert_eq!(weekly.len(), 12);
    let monday = now - TimeDelta::days(i64::from(now.weekday().num_days_from_monday()));
    assert_eq!(weekly[11]["week_start"], day(monday));
    assert_eq!(weekly[0]["week_start"], day(monday - TimeDelta::weeks(11)));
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
    // Every flag raised in the window, open or cleared, is a cause.
    assert_eq!(
        data["projects"][0]["failure_causes"],
        json!({"check_failed": 2})
    );
    // The cancelled task neither completed, failed nor merged; beta's row holds only its flag.
    assert_eq!(
        data["projects"][1],
        json!({
            "project_id": beta,
            "throughput": {"completed": 0, "failed": 0, "merged": 0},
            "cycle_time_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
            "unblocked_queue_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
            "blocked_by_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
            "review_rounds": 0,
            "failure_causes": {"turn_failed": 1}
        })
    );

    // Ages run to the moment of each read, so only the rest of the report repeats.
    let timeless = |mut data: Value| {
        data["open"]["median_age_ms_by_status"] = Value::Null;
        data["open"]["oldest_red_pr"]["age_ms"] = Value::Null;
        data
    };
    let (mcp, is_error) = tool(&s, TOOL, json!({"period": "24h"})).await;
    assert!(!is_error, "{mcp}");
    assert_eq!(timeless(mcp["data"].clone()), timeless(data.clone()));

    let beta_only = report(&s, &format!("period=24h&project_id={beta}")).await;
    let mut cancelled = empty_summary();
    cancelled["tasks"] = json!(1);
    cancelled["maintenance_share"] = json!(0.0);
    cancelled["stuck_prs"] = json!(0);
    assert_eq!(beta_only["current"], cancelled);
    assert_eq!(beta_only["previous"], empty_summary());
    assert_eq!(beta_only["breakdowns"]["model"][0]["label"], "Unknown");
    assert_eq!(beta_only["open"]["total"], 0);
    assert_eq!(beta_only["open"]["oldest_red_pr"], Value::Null);
    assert_eq!(
        beta_only["attention_causes"]["total"],
        json!({"turn_failed": 1})
    );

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
        "period=2h",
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
async fn tasks_insights_answer_short_periods_over_http_and_mcp(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let now = Utc::now();
    task(alpha, None, "completed", None, Some(now), None, None).await;
    for _ in 0..2 {
        task(beta, None, "completed", None, Some(now), None, None).await;
    }

    for (period, buckets, minutes) in [
        ("1h", 12, 5),
        ("3h", 12, 15),
        ("6h", 24, 15),
        ("12h", 24, 30),
    ] {
        for (project, tasks) in [(None, 3), (Some(alpha), 1), (Some(beta), 2)] {
            let mut query = format!("period={period}");
            let mut arguments = json!({"period": period});
            if let Some(project) = project {
                query.push_str(&format!("&project_id={project}"));
                arguments["project_id"] = json!(project);
            }
            let (mcp, is_error) = tool(&s, TOOL, arguments).await;
            assert!(!is_error, "{mcp}");
            for data in [&report(&s, &query).await, &mcp["data"]] {
                assert_eq!(data["period"], period);
                assert_eq!(data["current"]["tasks"], tasks, "{query}");
                assert_eq!(data["previous"], empty_summary(), "{query}");
                assert_eq!(data["daily"], json!([]), "{query}");
                let from: DateTime<Utc> = data["from"].as_str().unwrap().parse().unwrap();
                let to: DateTime<Utc> = data["to"].as_str().unwrap().parse().unwrap();
                assert_eq!(to - from, TimeDelta::minutes(minutes) * buckets, "{query}");
                assert_eq!(to.timestamp() % (minutes * 60), 0, "{query}");
                let hourly = data["hourly"].as_array().unwrap();
                let starts: Vec<Value> = (0..buckets)
                    .map(|index| {
                        let start = from + TimeDelta::minutes(minutes) * index;
                        json!(start.format("%Y-%m-%dT%H:%M:00Z").to_string())
                    })
                    .collect();
                assert_eq!(
                    hourly
                        .iter()
                        .map(|row| row["hour"].clone())
                        .collect::<Vec<_>>(),
                    starts,
                    "{query}"
                );
                assert_eq!(
                    hourly
                        .iter()
                        .map(|row| row["tasks"].as_u64().unwrap())
                        .sum::<u64>(),
                    tasks,
                    "{query}"
                );
            }
        }
    }

    let (status, body) = call(&s, Method::GET, &format!("{PATH}?period=2h"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (refused, is_error) = tool(&s, TOOL, json!({"period": "2h"})).await;
    assert!(is_error);
    assert_eq!(refused["status"], 422);
    for body in [&body, &refused] {
        assert_eq!(code(body), "validation_failed");
        assert_eq!(
            body["error"]["message"],
            "Use period 1h, 3h, 6h, 12h, 24h, 7d, or 30d and a positive Project ID."
        );
    }
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_count_deploys_and_distinct_project_maintenance(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let query = format!("period=24h&project_id={alpha}");
    let from = report(&s, &query).await["from"]
        .as_str()
        .unwrap()
        .parse::<DateTime<Utc>>()
        .unwrap();
    let before = from - TimeDelta::milliseconds(1);
    // All tasks end in the current window. The previous merge deployed after the boundary.
    let ended = from + TimeDelta::minutes(10);
    let insert = async |merged, outcome: &str| {
        let id = task(alpha, None, "completed", None, Some(ended), merged, None).await;
        db::sql("UPDATE tasks SET deploy_outcome = ?2, deployed_at = CASE WHEN ?2 = 'verified' THEN ?3 END WHERE id = ?1")
            .unwrap()
            .bind(id)
            .bind(outcome.to_owned())
            .bind(db::ts(ended))
            .statement()
            .await
            .unwrap();
        id
    };
    insert(Some(before), "verified").await;
    let dependency = insert(Some(from), "failed").await;
    let both = insert(Some(from), "rolled_back").await;
    let ordinary = insert(Some(from), "verified").await;
    let repair = insert(None, "failed").await;
    let child = task(
        alpha,
        Some(dependency),
        "completed",
        None,
        Some(ended),
        None,
        None,
    )
    .await;
    let other = task(beta, None, "completed", None, Some(ended), None, None).await;

    // Only integer IDs in the task's own Project count, even in a finished round.
    db::sql(
        "INSERT INTO task_maintenance_rounds (project_id, week, task_ids, finished_at)
         VALUES (?1, '2026-W01', ?2, ?3), (?4, '2026-W02', ?5, NULL)",
    )
    .unwrap()
    .bind(alpha)
    .bind(json!([dependency, dependency, both, child, ordinary.to_string()]).to_string())
    .bind(db::ts(ended))
    .bind(beta)
    .bind(json!([ordinary, other]).to_string())
    .statement()
    .await
    .unwrap();
    db::sql(
        "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
         VALUES (?1, 'main', 'base', 'build', ?2, ?3), (?1, 'main', 'base', 'test', ?4, ?3),
                (?5, 'main', 'base', 'build', ?6, ?3)",
    )
    .unwrap()
    .bind(alpha)
    .bind(both)
    .bind(db::ts(ended))
    .bind(repair)
    .bind(beta)
    .bind(ordinary)
    .statement()
    .await
    .unwrap();

    let data = report(&s, &query).await;
    let previous = &data["previous"];
    assert_eq!(previous["tasks"], 1);
    assert_eq!(previous["settled_deploys"], 1);
    assert_eq!(previous["failed_deploys"], 0);
    assert_eq!(previous["failed_deploy_share"], 0.0);
    assert_eq!(previous["maintenance_share"], 0.0);
    for numbers in [&data["current"], &data["hourly"][0]] {
        assert_eq!(numbers["tasks"], 4);
        assert_eq!(numbers["merged"], 3);
        assert_eq!(numbers["failed_deploys"], 2);
        assert_eq!(numbers["settled_deploys"], 3);
        assert_eq!(numbers["failed_deploy_share"], 2.0 / 3.0);
        assert_eq!(numbers["maintenance_tasks"], 3);
        assert_eq!(numbers["maintenance_share"], 0.75);
    }
    let all = report(&s, "period=24h").await;
    assert_eq!(all["current"]["tasks"], 5);
    assert_eq!(all["current"]["maintenance_tasks"], 4);
    assert_eq!(all["current"]["maintenance_share"], 0.8);
    let week = report(&s, &format!("period=7d&project_id={alpha}")).await;
    let (daily, _) = bucket(&week["daily"], "date", &day(from));
    assert_eq!(daily["failed_deploys"], 2);
    assert_eq!(daily["maintenance_tasks"], 3);
    assert_eq!(week["current"]["failed_deploy_share"], 0.5);
    assert_eq!(week["current"]["maintenance_share"], 0.6);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_typed_summary_keeps_its_project_contract(app: Application) {
    let s = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let insights = app.resolve::<dyn TaskInsights>().await;
    let now = Utc::now();
    let window = now - TimeDelta::days(1)..now;
    enable_tasks(&s).await;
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
                "unblocked_queue_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "blocked_by_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "review_rounds": 2,
                "failure_causes": {"check_failed": 2, "turn_failed": 1}
            },
            {
                "project_id": beta,
                "throughput": {"completed": 0, "failed": 1, "merged": 0},
                "cycle_time_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "unblocked_queue_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "blocked_by_wait_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
                "review_rounds": 0,
                "failure_causes": {"turn_failed": 1}
            }
        ])
    );
    assert!(
        insights
            .summary(
                &*host,
                Some(beta),
                end - TimeDelta::days(1)..end - TimeDelta::hours(1)
            )
            .await
            .unwrap()
            .is_empty()
    );
}

/// An Instance of `project` on node `n`, by `name` and `kind`, deploying automatically or not.
async fn instance(project: i64, name: &str, kind: &str, auto_deploy: i64) {
    db::sql(
        "INSERT INTO instances (project_id, node, name, status, kind, auto_deploy, created_at, updated_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'n'), ?2, 'active', ?3, ?4, 't', 't')",
    )
    .unwrap()
    .bind(project)
    .bind(name)
    .bind(kind)
    .bind(auto_deploy)
    .statement()
    .await
    .unwrap();
}

/// A Conn conversation `agent` ran, with `tokens` complete tokens.
async fn conversation(agent: i64, thread: &str, tokens: u64) {
    db::sql(
        "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model, usage)
         VALUES (?1, 'env', ?2, 'codex', 'm', ?3)",
    )
    .unwrap()
    .bind(agent)
    .bind(thread)
    .bind(usage_json(tokens, 0))
    .statement()
    .await
    .unwrap();
}

/// `task:insights` for `project` over the last 24 hours.
async fn current(s: &TestState, project: i64) -> Value {
    report(s, &format!("period=24h&project_id={project}")).await["current"].clone()
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_wait_for_automatic_deploys_and_count_each_conversation_once(
    app: Application,
) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let now = Utc::now();
    crate::db::insert_node("n", "ssh.example.com", &[], now)
        .await
        .unwrap();
    let end = now - TimeDelta::hours(2);
    // A tracked task ready a minute before its merge two hours ago, with no merge commit recorded.
    let merged = async |project: i64| {
        let id = task(
            project,
            None,
            "completed",
            Some(end - TimeDelta::seconds(90)),
            Some(end),
            Some(end),
            None,
        )
        .await;
        ready(id, end - TimeDelta::seconds(60)).await;
        id
    };

    // A manual production Instance is what serves, so the automatic default deploys nothing that counts: judged now.
    let manual = project(&s, "manual-production").await;
    instance(manual, "production", "production", 0).await;
    instance(manual, "default", "development", 1).await;
    merged(manual).await;
    assert_eq!(current(&s, manual).await["touchless_share"], 1.0);
    // An automatic production Instance, or an automatic default with no production one, deploys every merge: a merge
    // waits for its verified deploy, even with no merge commit to verify it by.
    let production = project(&s, "auto-production").await;
    instance(production, "production", "production", 1).await;
    let waiting = merged(production).await;
    assert_eq!(
        current(&s, production).await["touchless_share"],
        Value::Null
    );
    db::sql("UPDATE tasks SET deployed_at = ?2, deploy_outcome = 'verified' WHERE id = ?1")
        .unwrap()
        .bind(waiting)
        .bind(db::ts(end + TimeDelta::seconds(30)))
        .statement()
        .await
        .unwrap();
    let verified = current(&s, production).await;
    assert_eq!(
        (&verified["touchless_share"], &verified["deploy_wait_ms"]),
        (&json!(1.0), &json!(30_000))
    );
    let default = project(&s, "auto-default").await;
    instance(default, "default", "development", 1).await;
    let failed = merged(default).await;
    assert_eq!(current(&s, default).await["touchless_share"], Value::Null);
    db::sql("UPDATE tasks SET deploy_outcome = 'failed' WHERE id = ?1")
        .unwrap()
        .bind(failed)
        .statement()
        .await
        .unwrap();
    assert_eq!(current(&s, default).await["touchless_share"], 0.0);

    // A Hub-released Project waits for each merge's deploy unless a pure non-Hub merge recorded `untracked`, which
    // settles touchless immediately with no deploy wait and zero failed or settled deploys.
    let hub_release = project(&s, "hub-release").await;
    let identity = crate::hub_release::service()
        .await
        .unwrap()
        .source
        .identity();
    db::sql(
        "UPDATE projects SET source_access = 'github_app', repository_identity = ?2 WHERE id = ?1",
    )
    .unwrap()
    .bind(hub_release)
    .bind(identity)
    .statement()
    .await
    .unwrap();
    let untracked = merged(hub_release).await;
    assert_eq!(
        current(&s, hub_release).await["touchless_share"],
        Value::Null
    );
    db::sql("UPDATE tasks SET deploy_outcome = 'untracked' WHERE id = ?1")
        .unwrap()
        .bind(untracked)
        .statement()
        .await
        .unwrap();
    let untracked_numbers = current(&s, hub_release).await;
    assert_eq!(
        (
            &untracked_numbers["touchless_share"],
            &untracked_numbers["deploy_wait_ms"],
            &untracked_numbers["failed_deploys"],
            &untracked_numbers["settled_deploys"],
        ),
        (&json!(1.0), &Value::Null, &json!(0), &json!(0))
    );

    // No Instance: judged at once. An operator verb in the very millisecond the task became ready touches it.
    let plain = project(&s, "plain").await;
    let untouched = merged(plain).await;
    let touched = merged(plain).await;
    operator(touched, "task:wake", end - TimeDelta::seconds(60)).await;
    // A reviewer replaced in a new conversation keeps both conversations' tokens, each once; its own row holds only
    // the current one's. An agent with no kept conversation counts its row's usage.
    let reviewer = agent(untouched, untouched, "reviewer", "m", Usage::Complete(300)).await;
    conversation(reviewer, "first", 500).await;
    conversation(reviewer, "second", 300).await;
    agent(touched, touched, "implementer", "m", Usage::Complete(200)).await;
    let numbers = current(&s, plain).await;
    assert_eq!(
        (&numbers["touchless_share"], &numbers["tokens"]),
        (&json!(0.5), &json!(1000))
    );
}

/// A person's touch on the pull request on GitHub keeps a merge from being touchless and leaves its first pass. An open
/// task is stuck on its attention first, at once while it waits for review on a draft, and once its merge queue refusal
/// stood an hour; a fresher refusal is the queue still at work.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_count_github_touches_and_stuck_refusals(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let now = Utc::now();
    let end = now - TimeDelta::hours(2);
    let plain = project(&s, "plain").await;
    let mut merges = Vec::new();
    for index in 0..2u64 {
        let id = task(
            plain,
            None,
            "completed",
            Some(end - TimeDelta::seconds(90)),
            Some(end),
            Some(end),
            None,
        )
        .await;
        ready(id, end - TimeDelta::seconds(60)).await;
        published(id, 100 + index, end - TimeDelta::seconds(30)).await;
        first_ci(id, plain, "passed").await;
        merges.push(id);
    }
    db::sql("UPDATE tasks SET external_touch = 1 WHERE id = ?1")
        .unwrap()
        .bind(merges[0])
        .statement()
        .await
        .unwrap();
    let numbers = current(&s, plain).await;
    assert_eq!(
        (&numbers["touchless_share"], &numbers["pr_first_pass"]),
        (&json!(0.5), &json!(1.0))
    );

    let stuck = project(&s, "stuck").await;
    for (status, attention, refusal, minutes) in [
        (
            "waiting_for_review",
            None,
            Some("tasks.pr_merge.not_ready"),
            0,
        ),
        (
            "waiting_for_review",
            None,
            Some("tasks.pr_merge.ci_not_green"),
            60,
        ),
        (
            "waiting_for_review",
            None,
            Some("tasks.pr_merge.ci_not_green"),
            5,
        ),
        (
            "waiting_for_review",
            Some("check_failed"),
            Some("tasks.pr_merge.not_ready"),
            0,
        ),
        ("running", None, None, 180),
    ] {
        let id = task(
            stuck,
            None,
            status,
            Some(now - TimeDelta::hours(3)),
            None,
            None,
            attention,
        )
        .await;
        db::sql("UPDATE tasks SET admission_refusal = ?2, updated_at = ?3 WHERE id = ?1")
            .unwrap()
            .bind(id)
            .bind(refusal)
            .bind(db::ts(now - TimeDelta::minutes(minutes)))
            .statement()
            .await
            .unwrap();
    }
    let open = &report(&s, &format!("period=24h&project_id={stuck}")).await["open"];
    assert_eq!(open["total"], 5);
    assert_eq!(open["stuck_count"], 3);
    assert_eq!(
        open["stuck_by_reason"],
        json!({"check_failed": 1, "pr_not_ready": 1, "tasks.pr_merge.ci_not_green": 1})
    );
}

/// A refusal the merge queue records starts the hour it may stand before its task is stuck, however long ago the task
/// last changed; recording the same refusal again keeps that clock.
#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_count_a_fresh_admission_refusal_as_stuck_only_after_an_hour(
    app: Application,
) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let reviews = app
        .resolve::<dyn orbit_extension::task_merge::TaskReviews>()
        .await;
    let now = Utc::now();
    let quiet = project(&s, "quiet").await;
    let id = task(
        quiet,
        None,
        "waiting_for_review",
        Some(now - TimeDelta::hours(2)),
        None,
        None,
        None,
    )
    .await;
    let updated_at = async || -> String {
        db::sql("SELECT updated_at FROM tasks WHERE id = ?1")
            .unwrap()
            .bind(id)
            .scalar()
            .await
            .unwrap()
            .unwrap()
    };
    let open = async || report(&s, &format!("period=24h&project_id={quiet}")).await["open"].clone();
    let refusal = "tasks.pr_merge.ci_not_green";

    reviews
        .set_admission_refusal(id, Some(refusal.to_owned()))
        .await
        .unwrap();
    assert_eq!(open().await["stuck_count"], 0);
    let recorded = updated_at().await;
    assert_ne!(recorded, db::ts(now - TimeDelta::hours(2)));
    reviews
        .set_admission_refusal(id, Some(refusal.to_owned()))
        .await
        .unwrap();
    assert_eq!(updated_at().await, recorded);

    // Match the report clock's millisecond precision so SQLite cannot round the
    // refusal time up and make it appear one millisecond short of an hour.
    db::sql("UPDATE tasks SET updated_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(db::ts(now.trunc_subsecs(3) - TimeDelta::hours(1)))
        .statement()
        .await
        .unwrap();
    let open = open().await;
    assert_eq!(open["stuck_count"], 1);
    assert_eq!(open["stuck_by_reason"], json!({ (refusal): 1 }));
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn metrics_task_insights_scrapes_tasks_history_and_handles_disabled_switches(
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

    enable_tasks(&s).await;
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

    assert_eq!(switch(&s, "tasks", "disable").await.0, StatusCode::OK);
    let disabled = scrape().await;
    disabled
        .assert_ok()
        .assert_header("content-type", content_type);
    assert_eq!(disabled.text(), "");
}

/// Over several agents and conversations, task insights counts complete usage only. The task read also shows what a
/// conversation with a missing turn reported, so known tokens never disappear while a turn starts.
#[laravel::test(app = crate::app::testing_mcp)]
async fn a_task_shows_partial_usage_that_task_insights_leaves_out(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let project = project(&s, "alpha").await;
    let end = Utc::now() - TimeDelta::hours(2);
    let task = task(project, None, "completed", Some(end), Some(end), None, None).await;
    let implementer = agent(task, task, "implementer", "m", Usage::Complete(9000)).await;
    for (thread, usage) in [
        ("one", usage_json(1000, 0)),
        ("two", usage_json(500, 0)),
        ("partial", usage_json(70, 1)),
    ] {
        db::sql(
            "INSERT INTO task_agent_conversations (agent_id, environment_id, conversation_id, provider, model, usage)
             VALUES (?1, 'env', ?2, 'codex', 'm', ?3)",
        )
        .unwrap()
        .bind(implementer)
        .bind(thread)
        .bind(usage)
        .statement()
        .await
        .unwrap();
    }
    agent(task, task, "reviewer", "m", Usage::Complete(300)).await;
    let reported = report(&s, "period=24h").await["current"]["tokens"].clone();
    assert_eq!(reported, 1800);
    let (status, body) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tokens"], 1800 + 70);
    assert_eq!(body["data"]["number"], 1);
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_splits_pr_review_ready_and_queue_intervals(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let now = Utc::now();
    let end = now - TimeDelta::minutes(5);
    let at = |seconds: i64| end + TimeDelta::seconds(seconds);
    let project = project(&s, "intervals").await;

    // Task with explicit pr_ready_at and pr_enqueued_at timestamps:
    // published -120s -> ready -50s (70s review) -> enqueued -40s (10s ready-to-enqueue) -> merged 0s (40s queue).
    let tracked = task(
        project,
        None,
        "completed",
        Some(at(-180)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    published(tracked, 10, at(-120)).await;
    db::sql(
        "UPDATE task_publications SET pr_ready_at = ?2, pr_enqueued_at = ?3 WHERE task_id = ?1",
    )
    .unwrap()
    .bind(tracked)
    .bind(db::ts(at(-50)))
    .bind(db::ts(at(-40)))
    .statement()
    .await
    .unwrap();

    // Direct-merge or historical task with no pr_enqueued_at stays out of pr_queue_wait_ms
    // and pr_ready_to_enqueue_ms, and unrecorded pr_ready_at stays out of pr_review_wait_ms.
    let direct = task(
        project,
        None,
        "completed",
        Some(at(-260)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    published(direct, 11, at(-200)).await;
    db::sql("UPDATE task_publications SET pr_ready_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(direct)
        .bind(db::ts(at(-90)))
        .statement()
        .await
        .unwrap();

    let historical = task(
        project,
        None,
        "completed",
        Some(at(-300)),
        Some(end),
        Some(end),
        None,
    )
    .await;
    published(historical, 12, at(-240)).await;

    let data = report(&s, &format!("period=24h&project_id={project}")).await;
    let current = &data["current"];
    // Nearest-rank median over [120_000, 200_000, 240_000] -> 200_000 (full PR lifetime).
    assert_eq!(current["pr_merge_wait_ms"], 200_000);
    // Observed pr_ready_at samples only: [70_000, 110_000] -> nearest-rank median 70_000.
    assert_eq!(current["pr_review_wait_ms"], 70_000);
    // Only the queued task recorded both pr_ready_at and pr_enqueued_at: 10_000.
    assert_eq!(current["pr_ready_to_enqueue_ms"], 10_000);
    // Only the queued task recorded pr_enqueued_at (direct merge and historical excluded): 40_000.
    assert_eq!(current["pr_queue_wait_ms"], 40_000);
}

/// Flags `task` `turn_failed` at `at` with `message`, as the workflow does; the same reason again only changes the message.
async fn flag_turn_failed(task: i64, message: &str, at: DateTime<Utc>) {
    db::sql(
        "UPDATE tasks SET attention_reason = 'turn_failed', attention_message = ?2,
             attention_since = coalesce(attention_since, ?3), updated_at = ?3 WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(message)
    .bind(db::ts(at))
    .statement()
    .await
    .unwrap();
}

async fn clear_attention(task: i64, at: DateTime<Utc>) {
    db::sql(
        "UPDATE tasks SET attention_reason = NULL, attention_message = NULL, attention_since = NULL, updated_at = ?2
         WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(db::ts(at))
    .statement()
    .await
    .unwrap();
}

/// Records failed run `run` of `task`; a `stopped` one belongs to the task's open flag.
async fn failed_run(
    task: i64,
    run: &str,
    reason: &str,
    retries: i64,
    outcome: &str,
    at: DateTime<Utc>,
) {
    db::sql(
        "INSERT INTO task_turn_failures
             (task_id, agent_id, run_id, reason, error_class, error_code, retries, outcome, failed_at, attention_event_id)
         VALUES (?1, 1, ?2, ?3, 'provider_error', 'api_error_529', ?4, ?5, ?6,
                 CASE WHEN ?5 = 'stopped' THEN (SELECT id FROM task_attention_events
                                                WHERE task_id = ?1 AND cleared_at IS NULL) END)
         ON CONFLICT (task_id, run_id) DO NOTHING",
    )
    .unwrap()
    .bind(task)
    .bind(run)
    .bind(reason)
    .bind(retries)
    .bind(outcome)
    .bind(db::ts(at))
    .statement()
    .await
    .unwrap();
}

/// The typed reasons split the `turn_failed` count and leave every existing number as it was. Runs Orbit retried are
/// history, never an attention cause.
#[laravel::test(app = crate::app::testing_mcp)]
async fn turn_failure_insights_preserve_totals(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let now = Utc::now().trunc_subsecs(0);
    let at = |minutes: i64| now - TimeDelta::minutes(minutes);
    let running =
        async |project| task(project, None, "running", Some(at(50)), None, None, None).await;

    // A flag from before failures were typed, still open.
    let legacy = running(alpha).await;
    flag_turn_failed(
        legacy,
        "The agent turn failed in Conn (provider_error).",
        at(20),
    )
    .await;
    // A spent streak: three retried runs, then the stop. The same event delivered again adds nothing, and a later message
    // on the same flag does not change the reason.
    let spent = running(alpha).await;
    for (retries, run) in ["run-1", "run-2", "run-3"].into_iter().enumerate() {
        failed_run(
            spent,
            run,
            "server_error",
            i64::try_from(retries).unwrap(),
            "retried",
            at(18),
        )
        .await;
    }
    flag_turn_failed(spent, "Orbit's automatic retries are exhausted.", at(15)).await;
    for _ in 0..2 {
        failed_run(spent, "run-4", "rate_limited", 3, "stopped", at(15)).await;
    }
    flag_turn_failed(spent, "Conn did not acknowledge the agent prompt.", at(14)).await;
    // A cleared one of the other Project, and one run that recovered without a flag.
    let cleared = running(beta).await;
    flag_turn_failed(cleared, "failed", at(12)).await;
    failed_run(cleared, "run-5", "auth_failed", 0, "stopped", at(12)).await;
    clear_attention(cleared, at(11)).await;
    failed_run(cleared, "run-6", "transport_lost", 0, "retried", at(10)).await;
    db::sql("UPDATE task_turn_failures SET recovered_at = ?1 WHERE run_id = 'run-6'")
        .unwrap()
        .bind(db::ts(at(9)))
        .statement()
        .await
        .unwrap();
    // A retry that waits, or never ran because its task was cancelled, is no retry.
    failed_run(cleared, "run-waiting", "server_error", 0, "waiting", at(7)).await;
    // Outside the period, and a reason of a later version.
    failed_run(
        cleared,
        "run-old",
        "server_error",
        0,
        "retried",
        now - TimeDelta::days(9),
    )
    .await;
    failed_run(legacy, "run-new", "a_later_reason", 0, "retried", at(8)).await;

    let data = report(&s, "period=3h").await;
    assert_eq!(
        data["attention_causes"],
        json!({"active": {"turn_failed": 2}, "cleared": {"turn_failed": 1}, "total": {"turn_failed": 3}})
    );
    let failures = &data["turn_failures"];
    assert_eq!(failures["active"], json!({"rate_limited": 1, "unknown": 1}));
    assert_eq!(failures["cleared"], json!({"auth_failed": 1}));
    assert_eq!(
        failures["total"],
        json!({"auth_failed": 1, "rate_limited": 1, "unknown": 1})
    );
    for side in ["active", "cleared", "total"] {
        let sum: u64 = failures[side]
            .as_object()
            .unwrap()
            .values()
            .map(|count| count.as_u64().unwrap())
            .sum();
        assert_eq!(data["attention_causes"][side]["turn_failed"], sum, "{side}");
    }
    assert_eq!(
        failures["retried"],
        json!({"server_error": 3, "transport_lost": 1, "unknown": 1})
    );
    assert_eq!(failures["recovered"], json!({"transport_lost": 1}));
    let runs = failures["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 8);
    assert_eq!(runs[0]["outcome"], "waiting");
    assert_eq!(
        runs[2],
        json!({
            "task_id": cleared, "project_id": beta, "run_id": "run-6", "reason": "transport_lost",
            "error_class": "provider_error", "error_code": "api_error_529", "retries": 0, "outcome": "retried",
            "failed_at": at(10).format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "recovered_at": at(9).format("%Y-%m-%dT%H:%M:%SZ").to_string()
        })
    );
    assert_eq!(data["open"]["stuck_by_reason"], json!({"turn_failed": 2}));
    assert_eq!(
        data["projects"][0]["failure_causes"],
        json!({"turn_failed": 2})
    );

    // The Project filter covers every part, and a period without failures is empty.
    let beta_only = report(&s, &format!("period=3h&project_id={beta}")).await;
    assert_eq!(
        beta_only["turn_failures"]["total"],
        json!({"auth_failed": 1})
    );
    assert_eq!(
        beta_only["turn_failures"]["retried"],
        json!({"transport_lost": 1})
    );
    assert_eq!(
        beta_only["turn_failures"]["runs"].as_array().unwrap().len(),
        3
    );
    let gamma = project(&s, "gamma").await;
    let none = report(&s, &format!("period=3h&project_id={gamma}")).await;
    assert_eq!(
        none["turn_failures"],
        json!({"active": {}, "cleared": {}, "total": {}, "retried": {}, "recovered": {}, "runs": []})
    );
    let month = report(&s, "period=30d").await;
    assert_eq!(month["turn_failures"]["retried"]["server_error"], 4);

    // The task names the failed run behind its flag, and nothing for a flag no typed run raised.
    let show = async |task: i64| {
        let (status, body) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"]["attention"].clone()
    };
    let shown = show(spent).await;
    assert_eq!(shown["reason"], "turn_failed");
    assert_eq!(
        shown["message"],
        "Conn did not acknowledge the agent prompt."
    );
    assert_eq!(shown["failure"]["run_id"], "run-4");
    assert_eq!(shown["failure"]["reason"], "rate_limited");
    assert_eq!(shown["failure"]["retries"], 3);
    assert_eq!(show(legacy).await["failure"], Value::Null);
    assert_eq!(show(cleared).await, Value::Null);
}

/// A flag no Conn run raised counts under its cause, never as `unknown`. It is no failed run, so neither `runs` nor the task
/// names one, and a cause a later version stored still reads as `unknown`.
#[laravel::test(app = crate::app::testing_mcp)]
async fn turn_failure_insights_count_flags_without_a_run(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let alpha = project(&s, "alpha").await;
    let at = Utc::now().trunc_subsecs(0) - TimeDelta::minutes(5);
    let mut flagged = 0;
    for reason in ["dispatch_failed", "dispatch_failed", "a_later_reason"] {
        flagged = task(alpha, None, "running", Some(at), None, None, None).await;
        flag_turn_failed(flagged, "Conn did not acknowledge the agent prompt.", at).await;
        failed_run(
            flagged,
            &format!("flag:{flagged}"),
            reason,
            0,
            "stopped",
            at,
        )
        .await;
    }
    let stalled = task(alpha, None, "running", Some(at), None, None, None).await;
    flag_turn_failed(stalled, "The agent turn stalled.", at).await;
    failed_run(stalled, "run-1", "stalled", 0, "stopped", at).await;

    let failures = &report(&s, "period=3h").await["turn_failures"];
    let total = json!({"dispatch_failed": 2, "stalled": 1, "unknown": 1});
    assert_eq!(failures["total"], total);
    assert_eq!(failures["active"], total);
    let runs = failures["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["run_id"], "run-1");
    for (task, failure) in [(flagged, Value::Null), (stalled, json!("stalled"))] {
        let path = format!("/api/v1/tasks/{task}");
        let (status, body) = call(&s, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["attention"]["failure"]["reason"], failure);
    }
}

/// Starts a new running task of `project` at `started` after `wait` seconds in todo, `blocked` of them on blockers.
async fn started_after(project: i64, started: DateTime<Utc>, wait: i64, blocked: i64) -> i64 {
    let id = task(project, None, "running", Some(started), None, None, None).await;
    db::sql(
        "UPDATE tasks SET todo_since = ?2, blocked_wait_ms = ?3, blocked_wait_at = started_at WHERE id = ?1",
    )
    .unwrap()
    .bind(id)
    .bind(db::ts(started - TimeDelta::seconds(wait)))
    .bind(blocked * 1000)
    .statement()
    .await
    .unwrap();
    id
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn tasks_insights_splits_task_queue_wait(app: Application) {
    let s = state(&app).await;
    enable_tasks(&s).await;
    let alpha = project(&s, "alpha").await;
    let beta = project(&s, "beta").await;
    let idle = project(&s, "idle").await;
    let window = report(&s, "period=7d").await;
    let from = DateTime::parse_from_rfc3339(window["from"].as_str().unwrap())
        .unwrap()
        .to_utc();
    let waits = |numbers: &Value| {
        (
            numbers["unblocked_queue_wait_ms"].clone(),
            numbers["blocked_by_wait_ms"].clone(),
        )
    };
    assert_eq!(waits(&window["current"]), (Value::Null, Value::Null));

    // The current window holds a start on its first instant; one a millisecond before belongs to the previous one.
    let second_day = from + TimeDelta::hours(36);
    let merged = started_after(alpha, from, 10, 0).await;
    started_after(alpha, from - TimeDelta::milliseconds(1), 90, 20).await;
    started_after(alpha, second_day, 100, 60).await;
    started_after(alpha, second_day, 50, 20).await;
    started_after(alpha, second_day, 80, 80).await;
    started_after(beta, second_day, 200, 1).await;
    // The first task's pull request also merged through the queue: its own numbers do not move.
    db::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(merged)
        .bind(db::ts(second_day))
        .statement()
        .await
        .unwrap();
    published(merged, 1, second_day - TimeDelta::seconds(60)).await;
    db::sql("UPDATE task_publications SET pr_enqueued_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(merged)
        .bind(db::ts(second_day - TimeDelta::seconds(40)))
        .statement()
        .await
        .unwrap();
    // Untracked, missing and reversed waits, a wait counted up to another moment, more blocked than waited, and a
    // historical subtask are no samples.
    for change in [
        "UPDATE tasks SET blocked_wait_ms = NULL WHERE id = ?1",
        "UPDATE tasks SET blocked_wait_at = NULL WHERE id = ?1",
        "UPDATE tasks SET todo_since = NULL WHERE id = ?1",
        "UPDATE tasks SET started_at = NULL WHERE id = ?1",
        "UPDATE tasks SET todo_since = datetime(started_at, '+1 second') WHERE id = ?1",
        "UPDATE tasks SET blocked_wait_at = todo_since WHERE id = ?1",
        "UPDATE tasks SET blocked_wait_ms = 8000000 WHERE id = ?1",
        "UPDATE tasks SET number = NULL, position = 1, parent_id = (SELECT min(id) FROM tasks) WHERE id = ?1",
    ] {
        let id = started_after(alpha, second_day, 7_000, 3_000).await;
        db::sql(change).unwrap().bind(id).statement().await.unwrap();
    }

    let all = report(&s, "period=7d").await;
    assert_eq!(all["from"], window["from"], "the UTC day turned mid-test");
    // Unblocked: 0, 10, 30, 40 and 199 s. Blocked: 0, 1, 20, 60 and 80 s.
    assert_eq!(waits(&all["current"]), (json!(30_000), json!(20_000)));
    assert_eq!(waits(&all["previous"]), (json!(70_000), json!(20_000)));
    assert_eq!(all["current"]["pr_queue_wait_ms"], 40_000);
    assert_eq!(all["current"]["tasks"], 1);
    // Buckets follow the start too, and an empty one is null while a measured zero stays zero.
    let daily = &all["daily"];
    assert_eq!(waits(&daily[0]), (json!(10_000), json!(0)));
    assert_eq!(waits(&daily[1]), (json!(30_000), json!(20_000)));
    assert_eq!(waits(&daily[2]), (Value::Null, Value::Null));

    let projects = all["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["project_id"], alpha);
    assert_eq!(
        projects[0]["unblocked_queue_wait_seconds"],
        json!({"samples": 4, "p50": 10.0, "p90": 40.0, "p95": 40.0})
    );
    assert_eq!(
        projects[0]["blocked_by_wait_seconds"],
        json!({"samples": 4, "p50": 20.0, "p90": 80.0, "p95": 80.0})
    );
    // A Project whose tasks only started is there for its waits.
    assert_eq!(
        projects[1],
        json!({
            "project_id": beta,
            "throughput": {"completed": 0, "failed": 0, "merged": 0},
            "cycle_time_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
            "unblocked_queue_wait_seconds": {"samples": 1, "p50": 199.0, "p90": 199.0, "p95": 199.0},
            "blocked_by_wait_seconds": {"samples": 1, "p50": 1.0, "p90": 1.0, "p95": 1.0},
            "review_rounds": 0,
            "failure_causes": {}
        })
    );

    let one = report(&s, &format!("period=7d&project_id={alpha}")).await;
    assert_eq!(waits(&one["current"]), (json!(10_000), json!(20_000)));
    assert_eq!(one["projects"], json!([projects[0]]));
    let none = report(&s, &format!("period=7d&project_id={idle}")).await;
    assert_eq!(waits(&none["current"]), (Value::Null, Value::Null));
    assert_eq!(none["projects"], json!([]));
    // Hourly buckets carry both too.
    let recent = Utc::now() - TimeDelta::hours(2);
    started_after(idle, recent, 9, 4).await;
    let hours = report(&s, &format!("period=24h&project_id={idle}")).await;
    let (hourly, _) = bucket(&hours["hourly"], "hour", &hour(recent));
    assert_eq!(waits(hourly), (json!(5_000), json!(4_000)));
}

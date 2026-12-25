//! `pull-request:list` names the task that published each entry, with one task read for a whole page.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Value, json};

use super::{T, create, ready};
use crate::api::tests::{TestState, call};
use crate::db;

const ROWS: usize = 100;

async fn run(statement: &'static str, project: i64) {
    db::sql(statement)
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
}

async fn list(s: &TestState, query: &str) -> Vec<Value> {
    let path = format!("/api/v1/pull-requests?{query}");
    let (status, body) = call(s, Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["entries"].as_array().unwrap().clone()
}

#[laravel::test(app = crate::app::testing)]
async fn the_list_names_tasks_in_one_read_and_works_without_the_extension(app: Application) {
    let (s, project) = ready(&app).await;
    let brief =
        "## Problem\n- Broken\n## Expected outcome\n- Works\n## Guardrails\n- Keep the cart";
    let (status, task) = create(
        &s,
        json!({"project_id": project, "title": "Cart", "brief": brief, "objectives": super::review()}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{task}");
    for statement in [
        "INSERT INTO pr_sources (project_id, installation_id, repository_id, repository, state, updated_at)
         VALUES (?1, 1, 500, 'acme/shop', 'current', '2026-12-25 10:00:00+00:00')",
        "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
         INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, head_branch,
                                    head_sha, base_branch, created_at, updated_at, synced_at, row_hash)
         SELECT ?1, 500, i, 'acme/shop', 'Cart', 'https://github.com/acme/shop/pull/' || i, 'open', 'cart', 'abc',
                'main', 't', 't', 't', 'h' FROM n",
        "INSERT INTO task_publications (task_id, pull_request)
         SELECT id, '{\"number\": 100, \"url\": \"https://github.com/acme/shop/pull/100\", \"commit\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}'
         FROM tasks WHERE project_id = ?1",
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at, usage)
         SELECT id, id, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', 't', '{\"threadId\": \"t\", \"models\": [],
                \"turnsWithoutUsage\": 0, \"costUsd\": null, \"costSource\": \"unreported\", \"totals\": {\"inputTokens\": 1000,
                \"cachedInputTokens\": 0, \"cacheCreationTokens\": 0, \"outputTokens\": 200, \"reasoningTokens\": 0,
                \"otherInputTokens\": 30, \"otherOutputTokens\": 7, \"turns\": 2}}' FROM tasks WHERE project_id = ?1",
    ] {
        run(statement, project).await;
    }
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&log);
    laravel::db::listen(move |query| sink.lock().unwrap().push(query.sql.clone()));
    let queries = || {
        let mut queries = std::mem::take(&mut *log.lock().unwrap());
        queries.sort_unstable();
        queries
    };

    // The Activity log records only the first of repeated reads.
    list(&s, "limit=1").await;
    queries();
    let one = list(&s, "limit=1").await;
    let few = queries();
    let page = list(&s, "limit=100").await;
    let many = queries();
    assert_eq!((one.len(), page.len()), (1, ROWS));
    assert_eq!(few, many);
    // An empty page asks nothing of Tasks. Whatever else a full page runs is the whole cost of naming its tasks.
    assert_eq!(list(&s, "limit=100&q=nothing").await.len(), 0);
    let mut extra = many;
    for sql in queries() {
        let at = extra.iter().position(|other| *other == sql).unwrap();
        extra.remove(at);
    }
    assert_eq!(extra.len(), 1, "{extra:?}");
    assert!(extra[0].contains("task_publications"));

    let (_, shown) = call(
        &s,
        Method::GET,
        &format!("{T}/{}", task["data"]["id"]),
        None,
    )
    .await;
    let expected = json!({
        "id": task["data"]["id"], "number": 1, "projectCode": shown["data"]["project"]["code"], "tokens": 1237,
    });
    assert_eq!(shown["data"]["tokens"], 1237);
    assert_eq!(page[0]["number"], 100);
    assert_eq!(page[0]["task"], expected);
    assert!(page[1..].iter().all(|entry| entry.get("task").is_none()));
    let lookup = "/api/v1/pull-requests/lookup?repository=acme/shop&number=100";
    let (_, body) = call(&s, Method::GET, lookup, None).await;
    assert_eq!(body["data"]["entry"]["task"], expected);

    crate::db::extensions::set("tasks", false).await.unwrap();
    let page = list(&s, "limit=100").await;
    assert_eq!(page.len(), ROWS);
    assert!(page.iter().all(|entry| entry.get("task").is_none()));
}

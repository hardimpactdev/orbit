use std::time::Duration;

use axum::{
    Json, Router,
    extract::Path,
    http::{HeaderMap, header::AUTHORIZATION},
    routing::{get, post},
};
use chrono::{TimeDelta, Utc};
use orbit_extension::{Host, task_merge::TaskMergeQueue};

use super::*;
use crate::{
    api::tests::{SERVING_NODE, assert_operations_hold_none_of, record_serving},
    db::{self, instances},
    github::{tests::TEST_KEY, token::cache_tests::store_app},
};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MOVED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const PENDING: &str = "cccccccccccccccccccccccccccccccccccccccc";
const WRONG_CHECK: &str = "dddddddddddddddddddddddddddddddddddddddd";
const BRANCH: &str = "task-1-d3b88a7cb0954fe7adfe94c539c4aec2";
const TOKEN: &str = "ghs_factory_merge";

fn app() -> Application {
    let routes = Router::new()
        .route(
            "/repos/acme/probe-project/installation",
            get(|headers: HeaderMap| async move {
                app_auth(&headers);
                Json(json!({"id": 5, "app_id": 77, "app_slug": "orbit-acme"}))
            }),
        )
        .route("/app/installations/5/access_tokens", post(mint))
        .route("/repos/acme/probe-project/pulls/{number}", get(pull))
        .route("/users/{login}", get(bot))
        .route(
            "/repos/acme/probe-project/commits/{sha}/check-runs",
            get(checks),
        )
        .route(
            "/repos/acme/probe-project/commits/{sha}/status",
            get(statuses),
        )
        .route("/graphql", post(enqueue));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    crate::app::testing_mcp_with(move |state| state.github_api = api.clone().into())
}

fn app_auth(headers: &HeaderMap) {
    assert!(
        headers[AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("Bearer ey")
    );
}

fn token_auth(headers: &HeaderMap) {
    assert_eq!(headers[AUTHORIZATION], format!("Bearer {TOKEN}"));
}

async fn mint(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    app_auth(&headers);
    let permissions = json!({
        "checks": "read", "contents": "write", "pull_requests": "write", "statuses": "read"
    });
    assert_eq!(
        body,
        json!({"repositories": ["probe-project"], "permissions": permissions})
    );
    Json(json!({
        "token": TOKEN, "permissions": permissions,
        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
    }))
}

fn app_bot() -> Value {
    json!({"id": 18, "login": "orbit-acme[bot]", "type": "Bot"})
}

async fn bot(Path(login): Path<String>, headers: HeaderMap) -> Json<Value> {
    token_auth(&headers);
    assert_eq!(login, "orbit-acme[bot]");
    Json(app_bot())
}

async fn pull(Path(number): Path<u64>, headers: HeaderMap) -> Json<Value> {
    token_auth(&headers);
    let repo = json!({"id": 1, "full_name": "acme/probe-project"});
    let mut pr = json!({
        "number": number, "node_id": format!("PR_{number}"), "user": app_bot(),
        "head": {"sha": HEAD, "ref": BRANCH, "repo": repo},
        "base": {"sha": MOVED, "ref": "main", "repo": repo},
        "state": "open", "draft": false, "merged": false, "mergeable": null
    });
    match number {
        42 | 49 => {}
        43 => pr["head"]["sha"] = json!(MOVED),
        44 => pr["user"] = json!({"id": 19, "login": "alice", "type": "User"}),
        45 => pr["head"]["ref"] = json!("other-branch"),
        46 => pr["head"]["repo"] = json!({"id": 2, "full_name": "alice/probe-project"}),
        47 => pr["head"]["sha"] = json!(PENDING),
        48 => pr["head"]["sha"] = json!(WRONG_CHECK),
        50 => pr["user"]["id"] = json!(19),
        _ => panic!("unexpected pull request {number}"),
    }
    Json(pr)
}

async fn checks(Path(sha): Path<String>, headers: HeaderMap) -> Json<Value> {
    token_auth(&headers);
    assert!(matches!(sha.as_str(), HEAD | PENDING | WRONG_CHECK));
    let checked = if sha == WRONG_CHECK { HEAD } else { &sha };
    Json(json!({"total_count": 1, "check_runs": [
        {"name": "build", "head_sha": checked, "status": "completed", "conclusion": "success"}
    ]}))
}

async fn statuses(Path(sha): Path<String>, headers: HeaderMap) -> Json<Value> {
    token_auth(&headers);
    assert!(matches!(sha.as_str(), HEAD | PENDING | WRONG_CHECK));
    let status = if sha == PENDING { "pending" } else { "success" };
    Json(json!({"sha": sha, "total_count": 1, "statuses": [
        {"context": "test", "state": status}
    ]}))
}

async fn enqueue(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    token_auth(&headers);
    assert!(
        body["query"]
            .as_str()
            .unwrap()
            .contains("enqueuePullRequest")
    );
    let input = &body["variables"]["input"];
    assert_eq!(input["expectedHeadOid"], HEAD);
    match input["pullRequestId"].as_str().unwrap() {
        "PR_42" => Json(json!({"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id":"MQ_42"}}}})),
        "PR_49" => Json(json!({"errors":[{"message":"head changed before enqueue"}]})),
        id => panic!("an ineligible PR reached the queue: {id}"),
    }
}

async fn task(project: i64) -> i64 {
    let now = Utc::now();
    let instance = instances::insert(
        &instances::NewInstance {
            project_id: project,
            node: SERVING_NODE.into(),
            name: BRANCH.into(),
            branch: Some(BRANCH.into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    instances::restrict_guest(instance.id).await.unwrap();
    instances::set_status(instance.id, "active", now)
        .await
        .unwrap();
    let task: i64 = db::sql(
        "INSERT INTO tasks (project_id, title, brief, status, created_at, updated_at)
         VALUES (?1, 'test', 'test', 'waiting_for_review', ?2, ?2) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(db::ts(now))
    .scalar()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(BRANCH)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    db::sql(
        "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (1, ?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2)",
    )
    .unwrap()
    .bind(task)
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    for head in [HEAD, PENDING, WRONG_CHECK] {
        db::sql(
            "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
             VALUES (?1, ?1, 1, ?2, 'review', ?2, ?3, ?4)",
        )
        .unwrap()
        .bind(task)
        .bind(head)
        .bind(json!({
            "verdict": "approved", "commit": head, "blocking_findings": [],
            "title": "Ready", "body": "Reviewed"
        }).to_string())
        .bind(db::ts(now))
        .statement()
        .await
        .unwrap();
    }
    task
}

async fn run(app: &Application, queue: &dyn TaskMergeQueue, task: i64, pr: u64) -> db::Operation {
    let operation = queue.start(task, pr).await.unwrap();
    assert_eq!(operation.kind, "tasks.pr_merge");
    app.resolve::<dyn Host>()
        .await
        .wait_operation(operation.id, Duration::from_secs(5))
        .await
        .unwrap();
    db::get_operation(operation.id).await.unwrap().unwrap()
}

#[laravel::test(app = app)]
async fn factory_pr_merge_checks_task_authorship_review_and_ci_before_enqueuing(app: Application) {
    let s = state(&app).await;
    let queue = app.resolve::<dyn TaskMergeQueue>().await;
    let project = create_project(&s).await;
    record_serving().await;
    let task = task(project).await;
    store_app(TEST_KEY).await;
    assert_eq!(
        queue.start(task, 42).await.unwrap_err().code,
        "extension.disabled"
    );
    enable_factory(&s).await;
    assert_eq!(
        queue.start(task, 0).await.unwrap_err().code,
        "tasks.pr_merge.outside_task"
    );
    let op = run(&app, &*queue, task, 42).await;
    assert_eq!(
        op.error_code.as_deref(),
        Some("tasks.pr_merge.auto_merge_off")
    );
    assert_eq!(
        patch_project(&s, json!({"auto_merge": "on"})).await.0,
        StatusCode::OK
    );

    for (pr, code) in [
        (43, "review_required"),
        (44, "outside_author"),
        (45, "outside_task"),
        (46, "outside_task"),
        (47, "ci_not_green"),
        (48, "github"),
        (49, "github"),
        (50, "outside_author"),
    ] {
        let op = run(&app, &*queue, task, pr).await;
        assert_eq!(op.status, db::Status::Failed, "{pr}");
        assert_eq!(
            op.error_code.unwrap(),
            format!("tasks.pr_merge.{code}"),
            "{pr}"
        );
    }
    let op = run(&app, &*queue, task, 42).await;
    assert_eq!(op.status, db::Status::Succeeded);
    assert_operations_hold_none_of(&[TOKEN, "Reviewed"]).await;

    for path in [
        "/api/v1/tasks/1/pr-merge",
        "/api/v1/projects/probe-project/pr-merge",
    ] {
        assert_eq!(
            call(&s, Method::POST, path, None).await.0,
            StatusCode::NOT_FOUND
        );
    }
    let tools = tool_names(&s).await;
    assert!(!tools.iter().any(|name| name.contains("pr-merge")));
}

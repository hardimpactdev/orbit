use axum::http::Method;
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::*;

const SECRET: &str = "whsec-factory-0123456789abcdef";
const REPO: &str = "Acme/Probe-Project";

async fn deliver(s: &TestState, event: &str, payload: &Value, signed: bool) -> (StatusCode, Value) {
    let mut payload = payload.clone();
    payload["repository"] = json!({"full_name": REPO});
    let body = payload.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(if signed { body.as_bytes() } else { b"{}" });
    let signature = format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    );
    let response = s
        .app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("x-github-event", event)
        .header("x-hub-signature-256", signature)
        .header("content-type", "application/json")
        .body(body)
        .await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

async fn accepted(s: &TestState, event: &str, payload: &Value, handled: &str) {
    let (status, body) = deliver(s, event, payload, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"], json!({"event": event, "handled": handled}));
}

fn completed_check(field: &str, number: u64, head: &str) -> Value {
    json!({
        "action": "completed",
        (field): {"head_sha": head, "conclusion": "success", "pull_requests": [{"number": number}]}
    })
}

fn pull_event(action: &str, number: u64, head: &str, merged: bool) -> Value {
    json!({
        "action": action,
        "pull_request": {"number": number, "head": {"sha": head}, "merged": merged}
    })
}

async fn operations(kind: &str) -> Vec<db::OperationSummary> {
    db::list_operations(
        &db::OperationFilter {
            kind: Some(kind),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|(_, op)| op)
    .collect()
}

#[tokio::test]
async fn factory_webhook_requires_authorship_opt_in_and_green_ci_on_the_approved_head() {
    let github = MockGitHub::default();
    let app = factory_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        record_serving().await;
        enable_factory(&s).await;
        store_app_with_secret(TEST_KEY, Some(SECRET)).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;
        let pull = pull_json(61, BRANCH);
        github.lock().unwrap().pulls.insert(61, pull.clone());

        let ready = completed_check("check_run", 61, HEAD);
        accepted(&s, "check_run", &ready, "ignored").await; // auto_merge is off
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "on"})).await.0,
            StatusCode::OK
        );
        assert_eq!(
            deliver(&s, "check_run", &ready, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        accepted(&s, "push", &json!({"after": HEAD}), "ignored").await;
        accepted(
            &s,
            "check_run",
            &completed_check("check_run", 44, HEAD),
            "ignored",
        )
        .await;
        accepted(
            &s,
            "pull_request",
            &pull_event("opened", 44, HEAD, false),
            "ignored",
        )
        .await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["user"] =
            json!({"id": 19, "login": "alice", "type": "User"});
        accepted(&s, "check_run", &ready, "ignored").await;
        github.lock().unwrap().pulls.insert(61, pull.clone());

        let status = json!({"state": "success", "sha": HEAD, "branches": [{"name": BRANCH}]});
        accepted(
            &s,
            "status",
            &json!({"state": "success", "sha": HEAD, "branches": [{"name": "main"}]}),
            "ignored",
        )
        .await;
        accepted(
            &s,
            "status",
            &json!({"state": "failure", "sha": HEAD}),
            "ignored",
        )
        .await;
        assert_eq!(github.lock().unwrap().ci_reads, 0);

        github.lock().unwrap().failing_ci = true;
        accepted(&s, "status", &status, "ignored").await;
        assert_eq!(github.lock().unwrap().ci_reads, 2);
        {
            let mut github = github.lock().unwrap();
            github.failing_ci = false;
            github.moved_green = true;
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        }
        accepted(&s, "check_run", &ready, "ignored").await;
        accepted(
            &s,
            "pull_request",
            &pull_event("synchronize", 61, MOVED, false),
            "ignored",
        )
        .await;
        assert_eq!(github.lock().unwrap().ci_reads, 2);
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert!(github.lock().unwrap().queued.is_empty());

        github.lock().unwrap().pulls.insert(61, pull);
        accepted(&s, "status", &status, "scheduled").await;
        let op = operations("tasks.pr_merge").await.pop().unwrap();
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61]);
        assert_eq!(github.lock().unwrap().ci_reads, 4);
        accepted(&s, "check_run", &ready, "ignored").await;
        assert_eq!(operations("tasks.pr_merge").await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn factory_webhook_advances_dependency_group_on_confirmed_merges() {
    let github = MockGitHub::default();
    let app = factory_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, Some(SECRET)).await.map(|(task, _)| task);
        github.lock().unwrap().failing_ci = true;
        let registered = advance(&app, &tasks).await;
        assert_eq!(
            registered.error_code.as_deref(),
            Some("tasks.pr_merge.ci_not_green")
        );
        github.lock().unwrap().failing_ci = false;

        let follower = completed_check("check_suite", 62, HEAD);
        accepted(&s, "check_suite", &follower, "ignored").await;
        let leader = completed_check("check_suite", 61, HEAD);
        accepted(&s, "check_suite", &leader, "scheduled").await;
        let op = operations("tasks.dependency_merge").await.remove(0);
        assert_ne!(op.id, registered.id);
        assert_eq!(
            settled(&app, op.id, tasks[0]).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61]);

        let group_event = json!({
            "action": "checks_requested",
            "merge_group": {
                "head_ref": format!("refs/heads/gh-readonly-queue/main/pr-61-{BASE}"),
                "base_ref": "refs/heads/main",
                "head_sha": WRONG_CHECK,
            }
        });
        let before = github.lock().unwrap().ci_reads;
        accepted(&s, "merge_group", &group_event, "ignored").await;
        assert_eq!(github.lock().unwrap().ci_reads, before + 2);
        let closed = pull_event("closed", 61, HEAD, true);
        accepted(&s, "pull_request", &closed, "ignored").await; // GitHub has not confirmed the merge
        close(&github, 61, true);
        accepted(&s, "pull_request", &closed, "scheduled").await;
        let op = operations("tasks.dependency_merge").await.remove(0);
        assert_eq!(
            settled(&app, op.id, tasks[0]).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61, 62]);
        assert!(operations("tasks.pr_merge").await.is_empty());
    })
    .await;
}

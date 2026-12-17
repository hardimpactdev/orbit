use axum::http::Method;
use hmac::{Hmac, Mac};
use orbit_gateway_test_support::github::{TEST_KEY, store_app_with_secret};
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
async fn factory_insights_records_a_signed_merge_with_project_auto_merge_off() {
    let app = app();
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        record_serving().await;
        enable_factory(&s).await;
        store_app_with_secret(TEST_KEY, Some(SECRET)).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;

        let merged = Utc::now() - TimeDelta::minutes(10);
        db::sql("UPDATE tasks SET started_at = ?2 WHERE id = ?1")
            .unwrap()
            .bind(task)
            .bind(db::ts(merged - TimeDelta::seconds(42)))
            .statement()
            .await
            .unwrap();
        let mut event = pull_event("closed", 61, HEAD, true);
        event["pull_request"]["merged_at"] = json!(merged);
        assert_eq!(
            deliver(&s, "pull_request", &event, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (_, before) = call(&s, Method::GET, "/api/v1/task-insights", None).await;
        assert_eq!(before["data"]["projects"], json!([]));
        assert_eq!(before["data"]["current"]["merged"], 0);

        accepted(&s, "pull_request", &event, "ignored").await;
        accepted(&s, "pull_request", &event, "ignored").await;
        let (status, after) = call(&s, Method::GET, "/api/v1/task-insights", None).await;
        assert_eq!(status, StatusCode::OK, "{after}");
        // The merged task is still open, so it counts at its merge.
        assert_eq!(after["data"]["current"]["merged"], 1);
        assert_eq!(after["data"]["projects"][0]["project_id"], project);
        assert_eq!(
            after["data"]["projects"][0]["throughput"],
            json!({"completed": 0, "failed": 0, "merged": 1})
        );
        assert_eq!(
            after["data"]["projects"][0]["cycle_time_seconds"],
            json!({"samples": 1, "p50": 42.0, "p90": 42.0, "p95": 42.0})
        );
    })
    .await;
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

#[tokio::test]
async fn factory_webhook_starts_a_merge_round_for_a_conflicted_pr_with_red_ci() {
    let github = MockGitHub::default();
    let app = factory_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let group = group(&s, &github, Some(SECRET)).await;
        let (task, instance) = group[0];
        let now = Utc::now();
        let node = s.bus.agent().unwrap();
        db::record_seal_key(BUILD_NODE, &node.seal_key(BUILD_NODE))
            .await
            .unwrap();
        assert!(
            crate::presence::test_seen(BUILD_NODE, "0.1.0", now)
                .await
                .unwrap()
        );
        db::conn::reserve(instance, BUILD_NODE, "127.0.0.1", (3800, 3999), now)
            .await
            .unwrap();
        db::conn::set_environment_id(instance, "factory-task", now)
            .await
            .unwrap();
        instances::set_container(
            instance,
            "instance-fixture",
            "10.44.0.42",
            &format!("{BRANCH}-61"),
            PENDING,
            now,
        )
        .await
        .unwrap();
        db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
            .unwrap()
            .bind(task)
            .bind(json!({
                "work": task,
                "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"},
                "checked_mode": "pr_when_done",
                "step": {"Approved": HEAD}
            }).to_string())
            .statement()
            .await
            .unwrap();
        {
            // CI stays red until the branch merges the default branch.
            let mut github = github.lock().unwrap();
            github.failing_ci = true;
            github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        }

        let leader = completed_check("check_suite", 61, HEAD);
        accepted(&s, "check_suite", &leader, "scheduled").await;
        let op = operations("tasks.pr_merge").await.remove(0);
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        // The conflict goes straight to a merge round without waiting for green CI.
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert!(github.lock().unwrap().queued.is_empty());
        assert_eq!(
            node.runs()
                .iter()
                .map(|run| run.kind.as_str())
                .collect::<Vec<_>>(),
            [action::INSTANCE_TASK_MERGE_BASE, rpc::kind::TASK_TURN]
        );
    })
    .await;
}

const TRUSTED: &str = "Acme/Probe-Project:91;other/project:92";
const REQUEST: &str = "Keep the checkout working when the path contains spaces.";

fn feedback_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_TURN => {
            let prompt = params["prompt"].as_str().unwrap();
            let thread = if prompt.starts_with("Independently review") {
                assert!(prompt.contains(MOVED));
                "reviewer"
            } else {
                assert!(prompt.contains(REQUEST));
                "implementer"
            };
            Ok(json!({"thread_id": thread, "run_id": params["request_id"]}))
        }
        action::INSTANCE_CHECK => {
            assert_eq!(params["candidate_commit"], MOVED);
            assert!(params["merge_round"].is_null());
            Ok(json!({"exit_code": 0, "output": ""}))
        }
        rpc::kind::TASK_METRICS => Ok(json!({"usage":{"Err":""}, "line_diff":{"Err":""}})),
        _ => panic!("unexpected order {kind}"),
    }
}

async fn feedback_task(s: &TestState, github: &MockGitHub) -> (i64, i64) {
    let [(task, instance), ..] = group(s, github, Some(SECRET)).await;
    let now = Utc::now();
    let node = s.bus.agent().unwrap();
    db::record_seal_key(BUILD_NODE, &node.seal_key(BUILD_NODE))
        .await
        .unwrap();
    assert!(
        crate::presence::test_seen(BUILD_NODE, "0.1.0", now)
            .await
            .unwrap()
    );
    db::conn::reserve(instance, BUILD_NODE, "127.0.0.1", (3800, 3999), now)
        .await
        .unwrap();
    db::conn::set_environment_id(instance, "factory-feedback", now)
        .await
        .unwrap();
    instances::set_container(
        instance,
        "instance-fixture",
        "10.44.0.42",
        &format!("{BRANCH}-61"),
        PENDING,
        now,
    )
    .await
    .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(json!({
            "work": task,
            "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"},
            "checked_mode": "review_before_pr",
            "step": {"Approved": HEAD}
        }).to_string())
        .statement().await.unwrap();
    (task, instance)
}

fn conversation(number: u64, reviewer: u64, body: &str) -> Value {
    json!({
        "action": "created",
        "sender": {"id": 91},
        "issue": {"number": number, "pull_request": {"url": format!("https://api.github.com/repos/{REPO}/pulls/{number}")}},
        "comment": {"id": 70, "user": {"id": reviewer}, "body": body,
            "html_url": format!("https://github.com/{REPO}/pull/{number}#issuecomment-70")}
    })
}

async fn subtasks(s: &TestState, task: i64) -> Vec<Value> {
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["subtasks"].as_array().unwrap().clone()
}

#[tokio::test]
async fn factory_webhook_withdraws_queued_pr_and_waits_for_a_new_checked_reviewed_green_head() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        let green = completed_check("check_run", 61, HEAD);
        accepted(&s, "check_run", &green, "scheduled").await;
        let initial = operations("tasks.pr_merge").await.remove(0);
        assert_eq!(settled(&app, initial.id, task).await.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().queued, [61]);

        let feedback = conversation(61, 91, &format!("/fix {REQUEST}"));
        accepted(&s, "issue_comment", &feedback, "scheduled").await;
        assert!(github.lock().unwrap().queued.is_empty());
        accepted(&s, "issue_comment", &feedback, "ignored").await;
        // The round's turn goes out in its own Operation, after the delivery answered.
        for op in operations("tasks.feedback_dispatch").await {
            assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        }
        let work = subtasks(&s, task).await;
        assert_eq!(work.len(), 1);
        assert_eq!(work[0]["status"], "running");
        assert_eq!(work[0]["deliverables"][0]["type"], "review");
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(brief.contains(REQUEST) && brief.contains("#issuecomment-70"));

        accepted(&s, "check_run", &green, "ignored").await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let blocked = run(&app, &*queue, task, 61).await;
        assert_eq!(blocked.error_code.as_deref(), Some("tasks.pr_merge.review_required"));
        let receipt = |head| json!({"candidate_commit": head, "check_results": [], "verification_summary": "Checked the fix"});
        observe(&s, instance, "implementer", receipt(HEAD)).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Failed);
        assert!(!s.bus.agent().unwrap().runs().iter().any(|run| run.kind == action::INSTANCE_CHECK));

        observe(&s, instance, "implementer", receipt(MOVED)).await;
        let check = operations("tasks.check").await.into_iter().find(|op| op.id != check.id).unwrap();
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        let moved = completed_check("check_run", 61, MOVED);
        // Model the updated GitHub publication without an object-store or git push fixture.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        publication(task, 61, MOVED).await;
        accepted(&s, "check_run", &moved, "ignored").await;
        observe(&s, instance, "reviewer", json!({
            "commit": MOVED, "verdict": "approved", "blocking_findings": [], "title": "Fix checkout", "body": "Reviewed"
        })).await;
        assert_eq!(subtasks(&s, task).await[0]["status"], "completed");
        accepted(&s, "check_run", &moved, "ignored").await;
        github.lock().unwrap().moved_green = true;
        accepted(&s, "check_run", &moved, "scheduled").await;
        let op = operations("tasks.pr_merge").await.into_iter().find(|op| op.id != initial.id && op.id != blocked.id).unwrap();
        assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().queued, [61]);
        accepted(&s, "issue_comment", &feedback, "ignored").await;
        assert_eq!(github.lock().unwrap().queued, [61]);
    }).await;
}

#[tokio::test]
async fn factory_webhook_accepts_only_actionable_feedback_from_trusted_accounts_on_task_prs() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = feedback_task(&s, &github).await;
        assert_eq!(patch_project(&s, json!({"auto_merge": "off"})).await.0, StatusCode::OK);
        let command = format!("/fix {REQUEST}");
        let trusted = conversation(61, 91, &command);
        assert_eq!(deliver(&s, "issue_comment", &trusted, false).await.0, StatusCode::UNAUTHORIZED);
        let mut issue = trusted.clone();
        issue["issue"].as_object_mut().unwrap().remove("pull_request");
        for ignored in [conversation(61, 92, &command), conversation(44, 91, &command),
            conversation(61, 91, "This looks good."), issue] {
            accepted(&s, "issue_comment", &ignored, "ignored").await;
        }
        let pull = github.lock().unwrap().pulls[&61].clone();
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["user"] = json!({"id": 91, "login": "alice", "type": "User"});
        accepted(&s, "issue_comment", &trusted, "ignored").await;
        github.lock().unwrap().pulls.insert(61, pull);
        let review = |state, commit| json!({
            "action": "submitted", "pull_request": {"number": 61, "head": {"sha": HEAD}},
            "review": {"id": 70, "state": state, "commit_id": commit, "user": {"id": 91},
                "body": REQUEST, "html_url": format!("https://github.com/{REPO}/pull/61#pullrequestreview-70")}
        });
        accepted(&s, "pull_request_review", &review("approved", HEAD), "ignored").await;
        accepted(&s, "pull_request_review", &review("changes_requested", MOVED), "ignored").await;
        assert!(subtasks(&s, task).await.is_empty());
        assert!(s.bus.agent().unwrap().runs().is_empty());

        accepted(&s, "pull_request_review", &review("changes_requested", HEAD), "scheduled").await;
        let inline = json!({
            "action": "created", "pull_request": {"number": 61, "head": {"sha": HEAD}},
            "comment": {"id": 70, "commit_id": HEAD, "user": {"id": 91}, "body": command,
                "html_url": format!("https://github.com/{REPO}/pull/61#discussion_r70"), "path": "src/git.rs", "line": 12}
        });
        accepted(&s, "pull_request_review_comment", &inline, "scheduled").await;
        let work = subtasks(&s, task).await;
        assert_eq!(work.len(), 2);
        assert_eq!(work[0]["status"], "running");
        assert_eq!(work[1]["status"], "todo");
        assert!(work[1]["brief"].as_str().unwrap().contains("src/git.rs:12"));
        assert!(operations("tasks.pr_merge").await.is_empty());
    }).await;
}

/// [`feedback_node_order`], with a node that wakes a sleeping task instance.
fn waking_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_WAKE => {
            assert_eq!(params["conn"], true);
            Ok(json!({"wake": "resumed", "restore": "complete", "automatic_sleep": true}))
        }
        _ => feedback_node_order(kind, params),
    }
}

/// A node whose wake fails.
fn failing_wake_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_WAKE => Err(ActionError::coded(
            "conn.unready",
            "conn-server.service did not start",
        )),
        _ => feedback_node_order(kind, params),
    }
}

/// Delivers trusted feedback while the task instance sleeps and the node holds its wake, then drops the delivery, as
/// GitHub does when a webhook outlasts its timeout. Answers once the held wake is released.
async fn feedback_dropped_during_the_wake(
    app: &Application,
    github: &MockGitHub,
) -> (TestState, i64) {
    let s = state(app).await;
    let (task, instance) = feedback_task(&s, github).await;
    instances::set_power(instance, instances::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_WAKE);
    let delivery = {
        let s = s.clone();
        tokio::spawn(async move {
            let feedback = conversation(61, 91, &format!("/fix {REQUEST}"));
            deliver(&s, "issue_comment", &feedback, true).await
        })
    };
    agent.wait_for_held_receipt().await;
    delivery.abort();
    let _ = delivery.await;
    s.bus.release_held();
    (s, task)
}

/// Waits until the round's dispatch and the wake it asked for have ended, and the wake's end let go of the task.
async fn round_settled(s: &TestState, task: i64) {
    let host = s.app.resolve::<dyn Host>().await;
    for kind in ["tasks.feedback_dispatch", "tasks.wake"] {
        for _ in 0..200 {
            if let Some(op) = operations(kind).await.first()
                && host
                    .wait_operation(op.id, Duration::from_secs(5))
                    .await
                    .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    drop(host.lock("tasks", &task.to_string()).await.unwrap());
}

/// The task's turns Conn accepted, once the round's work has ended.
async fn turns_after_the_round(s: &TestState, task: i64) -> Vec<bus::fake::Run> {
    round_settled(s, task).await;
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == rpc::kind::TASK_TURN)
        .collect()
}

#[tokio::test]
async fn feedback_whose_delivery_is_dropped_during_the_wake_still_sends_its_round_once() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), waking_node_order, Some(TRUSTED));
    app.scope(async || {
        let (s, task) = feedback_dropped_during_the_wake(&app, &github).await;
        let turns = turns_after_the_round(&s, task).await;
        assert_eq!(turns.len(), 1, "{turns:?}");
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"], Value::Null, "{shown}");
        assert_eq!(shown["data"]["hub"]["power"], "awake", "{shown}");
    })
    .await;
}

#[tokio::test]
async fn feedback_whose_delivery_is_dropped_during_a_failed_wake_flags_wake_failed() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), failing_wake_node_order, Some(TRUSTED));
    app.scope(async || {
        let (s, task) = feedback_dropped_during_the_wake(&app, &github).await;
        assert!(turns_after_the_round(&s, task).await.is_empty());
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(
            shown["data"]["attention"]["reason"], "wake_failed",
            "{shown}"
        );
        let message = shown["data"]["attention"]["message"].as_str().unwrap();
        assert!(message.contains("conn.unready"), "{message}");
    })
    .await;
}

/// A trusted `/fix` conversation comment `id` on pull request 61.
fn fix_comment(id: u64, body: &str) -> Value {
    let mut comment = conversation(61, 91, body);
    comment["comment"]["id"] = json!(id);
    comment["comment"]["html_url"] = json!(format!(
        "https://github.com/{REPO}/pull/61#issuecomment-{id}"
    ));
    comment
}

#[tokio::test]
async fn two_feedback_deliveries_during_a_wake_are_both_recorded_and_run_in_order() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), waking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        instances::set_power(instance, instances::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(action::INSTANCE_WAKE);
        // Like GitHub, each delivery gives up when the Gateway does not answer in time.
        let patient = Duration::from_secs(3);
        let first = fix_comment(70, &format!("/fix {REQUEST} First."));
        let answered = tokio::time::timeout(patient, deliver(&s, "issue_comment", &first, true)).await;
        assert_eq!(answered.expect("the first delivery was answered").0, StatusCode::ACCEPTED);
        agent.wait_for_held_receipt().await;
        // The node still wakes the task instance when the second comment arrives.
        let second = fix_comment(71, &format!("/fix {REQUEST} Second."));
        let answered = tokio::time::timeout(patient, deliver(&s, "issue_comment", &second, true)).await;
        assert_eq!(answered.expect("the second delivery was answered").0, StatusCode::ACCEPTED);

        s.bus.release_held();
        round_settled(&s, task).await;
        let work = subtasks(&s, task).await;
        assert_eq!(work.len(), 2, "{work:?}");
        assert!(work[0]["brief"].as_str().unwrap().contains("First."));
        assert!(work[1]["brief"].as_str().unwrap().contains("Second."));
        let prompts = || {
            agent
                .runs()
                .into_iter()
                .filter(|run| run.kind == rpc::kind::TASK_TURN)
                .map(|run| run.params["prompt"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let sent = prompts();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("First."));

        // The first round ends: its delivery passes the check and its reviewer approves; the second round goes out.
        let receipt = json!({"candidate_commit": MOVED, "check_results": [], "verification_summary": "Fixed"});
        observe(&s, instance, "implementer", receipt).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        observe(&s, instance, "reviewer", json!({
            "commit": MOVED, "verdict": "approved", "blocking_findings": [], "title": "Fix checkout", "body": "Reviewed"
        })).await;
        let work = subtasks(&s, task).await;
        assert_eq!(work[0]["status"], "completed");
        let sent = prompts();
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent[2].contains("Second.") && !sent[2].contains("First."), "{}", sent[2]);
    })
    .await;
}

/// [`waking_node_order`], with a node that freezes a parked task instance.
fn parking_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_SLEEP_FROZEN => Ok(json!({"sleep": "frozen", "plan": "ready"})),
        _ => waking_node_order(kind, params),
    }
}

/// The Gateway's start parks the waiting task, and the node holds its freeze-only sleep until the test releases it.
async fn park_held(s: &TestState, instance: i64) {
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);
    crate::extensions::reconcile_runtime("tasks").await;
    agent.wait_for_held_receipt().await;
    assert_eq!(
        instances::get(instance).await.unwrap().unwrap().power,
        instances::power::AWAKE
    );
}

#[tokio::test]
async fn feedback_and_green_ci_during_a_park_are_answered_and_the_round_runs_after_the_sleep() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), parking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        park_held(&s, instance).await;

        // Like GitHub, each delivery gives up when the Gateway does not answer in time; the park holds no task lock.
        let patient = Duration::from_secs(3);
        let fix = fix_comment(70, &format!("/fix {REQUEST} During the park."));
        let answered =
            tokio::time::timeout(patient, deliver(&s, "issue_comment", &fix, true)).await;
        assert_eq!(
            answered.expect("the /fix delivery was answered").0,
            StatusCode::ACCEPTED
        );
        let green = completed_check("check_run", 61, HEAD);
        let (status, body) = tokio::time::timeout(patient, deliver(&s, "check_run", &green, true))
            .await
            .expect("the check_run delivery was answered");
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        // Acted on in order: the green head does not merge while the round the comment opened is pending.
        assert_eq!(body["data"]["handled"], "ignored", "{body}");
        assert!(operations("tasks.pr_merge").await.is_empty());
        // task:start is not refused for a held task lock either.
        let (_, started) = call(
            &s,
            Method::POST,
            &format!("/api/v1/tasks/{task}/start"),
            None,
        )
        .await;
        assert_ne!(started["error"]["code"], "extension.busy", "{started}");

        // The sleep ends; the round's wake waits for it, wakes the task instance, and sends the round's turn.
        s.bus.release_held();
        let turns = turns_after_the_round(&s, task).await;
        assert_eq!(turns.len(), 1, "{turns:?}");
        assert!(
            turns[0].params["prompt"]
                .as_str()
                .unwrap()
                .contains("During the park.")
        );
        let work = subtasks(&s, task).await;
        assert_eq!(work.len(), 1, "{work:?}");
        assert_eq!(work[0]["status"], "running");
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"], Value::Null, "{shown}");
        assert_eq!(shown["data"]["hub"]["power"], "awake", "{shown}");
        // Working again, not parked: one sleep, then one wake.
        let agent = s.bus.agent().unwrap();
        let power: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|run| {
                matches!(
                    run.kind.as_str(),
                    action::INSTANCE_SLEEP_FROZEN | action::INSTANCE_WAKE
                )
            })
            .map(|run| run.kind)
            .collect();
        assert_eq!(
            power,
            [action::INSTANCE_SLEEP_FROZEN, action::INSTANCE_WAKE]
        );
    })
    .await;
}

#[tokio::test]
async fn task_cancel_during_a_park_is_admitted_at_once() {
    let github = MockGitHub::default();
    let app = factory_app_with(Arc::clone(&github), parking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        park_held(&s, instance).await;
        let (status, body) = tokio::time::timeout(
            Duration::from_secs(3),
            call(
                &s,
                Method::POST,
                &format!("/api/v1/tasks/{task}/cancel"),
                None,
            ),
        )
        .await
        .expect("task:cancel was answered");
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        s.bus.release_held();
    })
    .await;
}

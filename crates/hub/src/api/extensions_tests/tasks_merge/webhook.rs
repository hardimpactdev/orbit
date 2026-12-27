use axum::http::Method;
use hmac::{Hmac, Mac};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};
use sha2::Sha256;

use super::*;

pub(super) const SECRET: &str = "whsec-factory-0123456789abcdef";
const REPO: &str = "Acme/Probe-Project";

async fn deliver(s: &TestState, event: &str, payload: &Value, signed: bool) -> (StatusCode, Value) {
    signed_delivery(s, event, payload, signed, None).await
}

/// The body of a signed delivery that GitHub answered with `202 Accepted`.
pub(super) async fn deliver_signed(s: &TestState, event: &str, payload: &Value) -> Value {
    let (status, body) = deliver(s, event, payload, true).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    body
}

/// A signed delivery with GitHub's delivery GUID, which makes a redelivery a duplicate.
async fn deliver_as(
    s: &TestState,
    event: &str,
    payload: &Value,
    guid: &str,
) -> (StatusCode, Value) {
    signed_delivery(s, event, payload, true, Some(guid)).await
}

async fn signed_delivery(
    s: &TestState,
    event: &str,
    payload: &Value,
    signed: bool,
    guid: Option<&str>,
) -> (StatusCode, Value) {
    let mut payload = payload.clone();
    payload["repository"] = json!({"full_name": REPO});
    let body = payload.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(if signed { body.as_bytes() } else { b"{}" });
    let signature = format!(
        "sha256={}",
        data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes())
    );
    let mut request = s
        .app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("x-github-event", event)
        .header("x-hub-signature-256", signature)
        .header("content-type", "application/json");
    if let Some(guid) = guid {
        request = request.header("x-github-delivery", guid);
    }
    let response = request.body(body).await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

pub(super) async fn accepted(s: &TestState, event: &str, payload: &Value, handled: &str) {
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

pub(super) async fn operations(kind: &str) -> Vec<db::OperationSummary> {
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
async fn tasks_insights_records_a_signed_merge_with_project_auto_merge_off() {
    let app = app();
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        record_serving().await;
        enable_tasks(&s).await;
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

async fn external_touch(task: i64) -> bool {
    db::sql("SELECT external_touch = 1 FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

/// A person who changes a task pull request by hand on GitHub records `external_touch` on its open task; the App's
/// own change, a bot's, or a delivery with no sender records nothing, and the merge queue reads them as before.
#[tokio::test]
async fn tasks_insights_records_a_person_touching_a_task_pull_request() {
    let app = app();
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        record_serving().await;
        enable_tasks(&s).await;
        store_app_with_secret(TEST_KEY, Some(SECRET)).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;
        let event = |action: &str, sender: Option<&str>| {
            let mut event = pull_event(action, 61, HEAD, false);
            if let Some(kind) = sender {
                event["sender"] = json!({"login": "someone", "type": kind});
            }
            event
        };

        accepted(
            &s,
            "pull_request",
            &event("enqueued", Some("Bot")),
            "ignored",
        )
        .await;
        accepted(
            &s,
            "pull_request",
            &event("converted_to_draft", None),
            "ignored",
        )
        .await;
        // Another pull request is not this task's.
        let mut other = event("converted_to_draft", Some("User"));
        other["pull_request"]["number"] = json!(62);
        accepted(&s, "pull_request", &other, "ignored").await;
        assert!(!external_touch(task).await);
        // A person's draft touches it, and a later touch keeps it touched.
        for action in ["converted_to_draft", "enqueued"] {
            accepted(&s, "pull_request", &event(action, Some("User")), "ignored").await;
            assert!(external_touch(task).await, "{action}");
        }
    })
    .await;
}

/// When the task's pull request last entered the merge queue.
async fn enqueued_at(task: i64) -> Option<String> {
    db::sql("SELECT pr_enqueued_at FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten()
}

/// Why the task's pull request is not queued, as `task:show` shows it.
pub(super) async fn admission_refusal(s: &TestState, task: i64) -> Value {
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["last_admission_refusal"].clone()
}

#[tokio::test]
async fn tasks_webhook_requires_authorship_opt_in_and_green_ci_on_the_approved_head() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = create_project(&s).await;
        record_serving().await;
        enable_tasks(&s).await;
        store_app_with_secret(TEST_KEY, Some(SECRET)).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;
        let pull = pull_json(61, BRANCH);
        github.lock().unwrap().pulls.insert(61, pull.clone());

        let ready = completed_check("check_suite", 61, HEAD);
        accepted(&s, "check_suite", &ready, "ignored").await; // auto_merge is off
        // Every check event on the published head reads its runs and statuses once; nothing more here.
        assert_eq!(github.lock().unwrap().ci_reads, 2);
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.auto_merge_off"
        );
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "on"})).await.0,
            StatusCode::OK
        );
        assert_eq!(
            deliver(&s, "check_suite", &ready, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        accepted(&s, "push", &json!({"after": HEAD}), "ignored").await;
        // Another author's pull request costs no CI read.
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 44, HEAD),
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
        assert_eq!(github.lock().unwrap().ci_reads, 2);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["user"] =
            json!({"id": 19, "login": "alice", "type": "User"});
        accepted(&s, "check_suite", &ready, "ignored").await;
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.outside_author"
        );
        github.lock().unwrap().pulls.insert(61, pull.clone());

        // Red CI on the head keeps it out of the queue while its live checks are red.
        github.lock().unwrap().failing_ci = true;
        accepted(
            &s,
            "status",
            &json!({"state": "failure", "sha": HEAD, "context": "test"}),
            "ignored",
        )
        .await;
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.ci_not_green"
        );
        github.lock().unwrap().failing_ci = false;
        assert!(operations("tasks.pr_merge").await.is_empty());

        // A new reviewed head is admitted once its own CI is green.
        approve(task, MOVED).await;
        publication(task, 61, MOVED).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        accepted(
            &s,
            "pull_request",
            &pull_event("synchronize", 61, MOVED, false),
            "ignored",
        )
        .await;
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.ci_not_green"
        );
        assert!(github.lock().unwrap().queued.is_empty());

        github.lock().unwrap().moved_green = true;
        accepted(
            &s,
            "status",
            &json!({"state": "success", "sha": MOVED, "branches": [{"name": BRANCH}]}),
            "scheduled",
        )
        .await;
        let op = operations("tasks.pr_merge").await.pop().unwrap();
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61]);
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        // A duplicate delivery finds the pull request queued and changes nothing, its admission time included.
        assert!(enqueued_at(task).await.is_some());
        let admitted = db::ts(Utc::now() - TimeDelta::minutes(12));
        db::sql("UPDATE task_publications SET pr_enqueued_at = ?2 WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .bind(&admitted)
            .statement()
            .await
            .unwrap();
        let moved = completed_check("check_suite", 61, MOVED);
        accepted(&s, "check_suite", &moved, "ignored").await;
        assert_eq!(operations("tasks.pr_merge").await.len(), 1);
        assert_eq!(enqueued_at(task).await.as_ref(), Some(&admitted));

        // GitHub's dequeue for the merge itself keeps the admission that led to it.
        let mut dequeued = pull_event("dequeued", 61, MOVED, false);
        dequeued["reason"] = json!("MERGE");
        accepted(&s, "pull_request", &dequeued, "ignored").await;
        assert_eq!(enqueued_at(task).await.as_ref(), Some(&admitted));

        // Out of the queue for another reason, the head is queued again: a new admission with its own time.
        github.lock().unwrap().queued.clear();
        dequeued["reason"] = json!("QUEUE_CLEARED");
        accepted(&s, "pull_request", &dequeued, "scheduled").await;
        let op = operations("tasks.pr_merge").await.remove(0);
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61]);
        assert!(enqueued_at(task).await.unwrap() > admitted);
    })
    .await;
}

/// A dequeue whose delivery failed comes again after the head was queued again, and once more after it merged: neither
/// takes the later admission. One that leaves the pull request out of the queue ends its admission.
#[tokio::test]
async fn tasks_insights_keep_an_admission_newer_than_a_replayed_dequeue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let [task, other, _] = group(&s, &github, Some(SECRET)).await.map(|(task, _)| task);
        let admit = async |task: i64, number: u64| {
            let green = completed_check("check_suite", number, HEAD);
            accepted(&s, "check_suite", &green, "scheduled").await;
            let op = operations("tasks.pr_merge").await.remove(0);
            assert_eq!(
                settled(&app, op.id, task).await.status,
                db::Status::Succeeded
            );
            enqueued_at(task).await.unwrap()
        };
        let dequeue = |number: u64, reason: &str| {
            let mut event = pull_event("dequeued", number, HEAD, false);
            event["reason"] = json!(reason);
            event
        };

        let first = admit(task, 61).await;
        let cleared = dequeue(61, "QUEUE_CLEARED");
        {
            let mut github = github.lock().unwrap();
            github.queued.clear();
            github.pull_fails = true;
        }
        let (status, body) = deliver(&s, "pull_request", &cleared, true).await;
        assert!(status.is_server_error(), "{status} {body}");
        github.lock().unwrap().pull_fails = false;
        let second = admit(task, 61).await;
        assert!(second > first);

        accepted(&s, "pull_request", &cleared, "ignored").await;
        assert_eq!(enqueued_at(task).await.as_ref(), Some(&second));
        github.lock().unwrap().queued.clear();
        close(&github, 61, true);
        accepted(&s, "pull_request", &cleared, "ignored").await;
        assert_eq!(enqueued_at(task).await, Some(second));

        admit(other, 62).await;
        github.lock().unwrap().queued.clear();
        accepted(&s, "pull_request", &dequeue(62, "MANUAL"), "ignored").await;
        assert_eq!(enqueued_at(other).await, None);
    })
    .await;
}

#[tokio::test]
async fn tasks_webhook_advances_dependency_group_on_confirmed_merges() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, Some(SECRET)).await.map(|(task, _)| task);
        register(&app, &tasks).await.unwrap();
        github.lock().unwrap().failing_ci = true;
        assert!(advance(&app, tasks[0]).await.is_none());
        assert_eq!(
            admission_refusal(&s, tasks[0]).await,
            "tasks.pr_merge.ci_not_green"
        );
        github.lock().unwrap().failing_ci = false;

        let follower = completed_check("check_suite", 62, HEAD);
        accepted(&s, "check_suite", &follower, "ignored").await;
        let leader = completed_check("check_suite", 61, HEAD);
        accepted(&s, "check_suite", &leader, "scheduled").await;
        let op = operations("tasks.dependency_merge").await.remove(0);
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

/// Readies the first task of [`group`] for a conflict round: its node online, its Instance's Conn environment, and an
/// approved, published head that an implementer delivered in its own conversation and a reviewer approved in another.
pub(super) async fn conflict_task(
    s: &TestState,
    github: &MockGitHub,
    secret: Option<&str>,
) -> (i64, i64) {
    let [(task, instance), ..] = group(s, github, secret).await;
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
            "step": {"Approved": HEAD}
        }).to_string())
        .statement()
        .await
        .unwrap();
    let implementer: i64 = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
             environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_subtask', 'claudeAgent', 'claude-opus-5-5', 'medium', 'done',
             'factory-task', 'implementer', ?2) RETURNING id",
    )
    .unwrap()
    .bind(task)
    .bind(db::ts(now))
    .scalar()
    .await
    .unwrap()
    .unwrap();
    db::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?1, ?2, 'delivered', 'delivery', ?3, ?4, ?5)",
    )
    .unwrap()
    .bind(task)
    .bind(implementer)
    .bind(HEAD)
    .bind(json!({"candidate_commit": HEAD, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Delivered"}).to_string())
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    // The reviewer that approved the conflicted head keeps its own conversation.
    db::sql("UPDATE task_agents SET environment_id = 'factory-task', conversation_id = 'approved-head' WHERE id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    (task, instance)
}

/// [`node_order`], with no bundle store: a publication fails at its export, as one that never reached GitHub does. The
/// park that follows a failed publication finds no room in swap, so the task instance stays awake.
pub(super) fn conflict_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_EXPORT => Err(ActionError::coded(
            "tasks.bundle_failed",
            "The fixture has no bundle store.",
        )),
        action::INSTANCE_SLEEP_FROZEN => Err(ActionError::coded(
            "instance.sleep_would_stop",
            "The fixture's memory does not fit in swap.",
        )),
        _ => node_order(kind, params),
    }
}

/// The node orders sent so far, by kind.
pub(super) fn runs(s: &TestState, kind: &str) -> Vec<Value> {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|run| run.kind == kind)
        .map(|run| run.params)
        .collect()
}

/// Implementer turns: each names the conversation of the agent that delivered the published commit.
fn implementer_turns(s: &TestState) -> usize {
    runs(s, rpc::kind::TASK_TURN)
        .iter()
        .filter(|turn| {
            !turn["prompt"]
                .as_str()
                .unwrap()
                .starts_with("Independently review")
        })
        .inspect(|turn| assert_eq!(turn["target"]["thread_id"], "implementer", "{turn}"))
        .count()
}

/// Waits until the task needs attention, while a background publication settles.
pub(super) async fn flagged(app: &Application, s: &TestState, task: i64) -> Value {
    let state = app.resolve::<crate::AppState>().await;
    let mut releases = state.locks.releases(Some(Duration::from_secs(10)));
    loop {
        let (_, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        if body["data"]["needs_attention"] == true {
            return body["data"].clone();
        }
        assert!(releases.next().await, "the task was never flagged: {body}");
    }
}

/// Waits for a conflict round's publication to fail, then lets its approved head land on the pull request.
pub(super) async fn flagged_publication(app: &Application, s: &TestState, task: i64) {
    let failed = flagged(app, s, task).await;
    assert_eq!(failed["attention"]["reason"], "publish_failed", "{failed}");
}

/// Waits for the park that follows a failed publication, whose freeze-only sleep the test held with
/// `hold_kind(action::INSTANCE_SLEEP_FROZEN)` before the approval. The park took the task lock before it sent that sleep.
/// Then releases the sleep and waits until the park ends without the task lock: [`conflict_node_order`] refuses the
/// sleep, its Operation fails, the task lock is free, no Operation holds the task instance, and the task instance is
/// still awake. A request after this never meets the park's task lock.
pub(super) async fn park_refused(app: &Application, task: i64, instance: i64) {
    let state = app.resolve::<crate::AppState>().await;
    state.bus.agent().unwrap().wait_for_held_receipt().await;
    let sleep = operations("instance.sleep").await.remove(0);
    assert!(sleep.finished_at.is_none());
    state.bus.release_held();
    let ended = settled(app, sleep.id, task).await;
    assert_eq!(
        (ended.status, ended.error_code.as_deref()),
        (db::Status::Failed, Some("instance.sleep_would_stop"))
    );
    let busy = crate::operations::instances::busy_kinds();
    assert!(
        crate::operations::instances::wait_until_free(
            &state,
            instance,
            &busy,
            Duration::from_secs(5)
        )
        .await,
        "the refused sleep still holds the task instance"
    );
    assert_eq!(
        instances::get(instance).await.unwrap().unwrap().power,
        instances::power::AWAKE
    );
}

#[tokio::test]
async fn tasks_webhook_starts_a_conflict_round_for_a_conflicted_pr_with_red_ci() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(SECRET)).await;
        {
            // CI stays red until the branch merges the default branch.
            let mut github = github.lock().unwrap();
            github.failing_ci = true;
            github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        }

        let mut red = completed_check("check_suite", 61, HEAD);
        red["check_suite"]["conclusion"] = json!("failure");
        accepted(&s, "check_suite", &red, "scheduled").await;
        let op = operations("tasks.resolve_conflicts").await.remove(0);
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        // A confirmed conflict goes to its round without reading CI and never to the queue, even with auto_merge on.
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        assert!(github.lock().unwrap().queued.is_empty());
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert_eq!(
            s.bus
                .agent()
                .unwrap()
                .runs()
                .iter()
                .map(|run| run.kind.as_str())
                .collect::<Vec<_>>(),
            [action::INSTANCE_TASK_MERGE_BASE, rpc::kind::TASK_TURN]
        );
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, HEAD),
            "ignored",
        )
        .await;
        assert_eq!(operations("tasks.resolve_conflicts").await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn tasks_webhook_signed_default_branch_push_and_resolve_conflicts_start_one_round_with_auto_merge_off()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = conflict_task(&s, &github, Some(SECRET)).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        db::sql("UPDATE tasks SET objectives=json_set(objectives,'$[0].requires_hosted_ci',json('true')) WHERE id=?1")
            .unwrap().bind(task).statement().await.unwrap();
        let instances_before = db::sql("SELECT COUNT(*) FROM instances")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
        {
            // Red or missing CI never matters: only GitHub's explicit `mergeable: false` confirms the conflict.
            let mut github = github.lock().unwrap();
            github.failing_ci = true;
            github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        }
        let push =
            json!({"ref": "refs/heads/main", "before": HEAD, "after": BASE, "deleted": false});

        // Untrusted, or for another branch: nothing is read, recorded or sent.
        assert_eq!(
            deliver(&s, "push", &push, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let elsewhere = json!({"ref": "refs/heads/feature", "after": BASE});
        accepted(&s, "push", &elsewhere, "ignored").await;
        assert!(s.bus.agent().unwrap().runs().is_empty());

        // A signed push to the default branch and Resolve conflicts race for the same confirmed conflict.
        let path = format!("/api/v1/tasks/{task}/resolve-conflicts");
        let (event, request) = tokio::join!(
            deliver_as(&s, "push", &push, "push-1"),
            call(&s, Method::POST, &path, None),
        );
        assert_eq!(event.0, StatusCode::ACCEPTED, "{}", event.1);
        let rounds = operations("tasks.resolve_conflicts").await;
        assert_eq!(rounds.len(), 1, "exactly one round");
        let round = rounds[0].id;
        match request.0 {
            StatusCode::ACCEPTED => assert_eq!(request.1["data"]["id"], json!(round)),
            StatusCode::CONFLICT => assert_eq!(code(&request.1), "extension.busy"),
            status => panic!("{status}: {}", request.1),
        }
        let started = settled(&app, round, task).await;
        assert_eq!(started.status, db::Status::Succeeded, "{:?}", started.error);
        let result = started.result.unwrap();
        assert_eq!(
            (
                &result["pull_request"],
                &result["head"],
                &result["base"],
                &result["outcome"]
            ),
            (&json!(61), &json!(HEAD), &json!(BASE), &json!("started"))
        );
        assert_eq!(runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_eq!(implementer_turns(&s), 1);

        // Repeats find the saved round: the same Operation, no second turn, no second fetch.
        let (status, again) = call(&s, Method::POST, &path, None).await;
        assert_eq!(
            (status, &again["data"]["id"]),
            (StatusCode::ACCEPTED, &json!(round)),
            "{again}"
        );
        let duplicate = deliver_as(&s, "push", &push, "push-1").await;
        assert_eq!(duplicate.1["data"]["handled"], "duplicate");
        let later = deliver_as(&s, "push", &push, "push-2").await;
        assert_eq!(later.1["data"]["handled"], "ignored");
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, HEAD),
            "ignored",
        )
        .await;
        assert_eq!(operations("tasks.resolve_conflicts").await.len(), 1);
        assert_eq!(runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_eq!(implementer_turns(&s), 1);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "running");

        s.bus
            .agent()
            .unwrap()
            .hold_kind(action::INSTANCE_SLEEP_FROZEN);
        // The implementer merges the pinned base; the check runs on the merge, then a fresh reviewer reviews it.
        observe(&s, instance, "implementer", json!({
            "candidate_commit": MOVED, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Merged main"
        })).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(
            settled(&app, check.id, task).await.status,
            db::Status::Succeeded
        );
        let checks = runs(&s, action::INSTANCE_CHECK);
        assert_eq!(checks.len(), 1);
        // The publication fails before it reaches GitHub. Only Resolve conflicts retries it.
        let failed = flagged(&app, &s, task).await;
        assert_eq!(failed["attention"]["reason"], "publish_failed", "{failed}");
        let message = failed["attention"]["message"].as_str().unwrap();
        assert!(
            message.contains("task:resolve-conflicts") && !message.contains("task:complete"),
            "{message}"
        );
        park_refused(&app, task, instance).await;
        accepted(&s, "push", &push, "ignored").await;

        // The checked commit landed on the same pull request before Orbit recorded it: record it, push nothing.
        {
            let mut github = github.lock().unwrap();
            let pull = github.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(MOVED);
            pull["mergeable"] = Value::Null;
            github.failing_ci=false;
            github.actions=vec![("verify","completed",Some("success"))];
            github.logs.insert("verify",Ok("GITHUB_TOKEN=ghs_syntheticprivatevalue\nverified checkout".into()));
        }
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
        let recovered = settled(&app, id, task).await;
        assert_eq!(recovered.result.unwrap()["outcome"], "already_published");
        crate::extensions::settle_background().await;
        // The review starts while hosted CI still runs.
        assert_eq!(runs(&s,rpc::kind::TASK_TURN).len(),2);
        github.lock().unwrap().moved_green=true;
        let queue=app.resolve::<dyn TaskMergeQueue>().await;
        queue.task_published(task).await.unwrap();
        let review = runs(&s, rpc::kind::TASK_TURN).pop().unwrap();
        let prompt=review["prompt"].as_str().unwrap();
        assert!(prompt.contains("runs alongside this review"));
        assert!(
            review["prompt"]
                .as_str()
                .unwrap()
                .starts_with("Independently review")
        );
        assert!(
            review["target"]["target"]["thread_id"].is_null(),
            "a fresh reviewer conversation: {review}"
        );
        assert!(
            review["target"]["target"]["title"]
                .as_str()
                .unwrap()
                .starts_with("Reviewer agent")
        );
        observe(
            &s,
            instance,
            "mcp:review:reviewer",
            json!({
                "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [],
                "title": "Resolve the conflict with main", "body": "Reviewed the merge"
            }),
        )
        .await;

        // Repair never queues, merges or adds a task instance, even after republication with green CI.

        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, MOVED),
            "ignored",
        )
        .await;
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        let shown = &shown["data"];
        assert_eq!(
            (
                &shown["status"],
                &shown["needs_attention"],
                &shown["pull_request"]["number"],
                &shown["pull_request"]["commit"]
            ),
            (
                &json!("waiting_for_review"),
                &json!(false),
                &json!(61),
                &json!(MOVED)
            ),
            "{shown}"
        );

        // The review and CI joined while mergeability was unknown.
        assert_eq!(github.lock().unwrap().ready_calls,0);
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        queue.task_published(task).await.unwrap();
        assert_eq!(github.lock().unwrap().ready_calls,1);
        assert!(github.lock().unwrap().queued.is_empty());
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert_eq!(
            db::sql("SELECT COUNT(*) FROM instances")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap(),
            instances_before
        );
        assert_eq!(implementer_turns(&s), 1);
        assert_eq!(runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_operations_hold_none_of(&[TOKEN, READ_TOKEN]).await;
    })
    .await;
}

pub(super) const TRUSTED: &str = "Acme/Probe-Project:91;other/project:92";
const REQUEST: &str = "Keep the checkout working when the path contains spaces.";

fn feedback_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_EXPORT | action::INSTANCE_SLEEP_FROZEN | rpc::kind::TASK_HISTORY => {
            conflict_node_order(kind, params)
        }
        rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
        // `{}` is no `task.work` reply, so the fake answers the clean checkout the delivery left.
        rpc::kind::TASK_WORK => Ok(json!({})),
        rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
        rpc::kind::TASK_TURN => {
            let prompt = params["prompt"].as_str().unwrap();
            let thread = if prompt.starts_with("Independently review") {
                assert!(prompt.contains(MOVED));
                assert_eq!(params["target"]["round"], HEAD);
                assert_eq!(params["target"]["commit"], MOVED);
                "mcp:review:reviewer"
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

#[tokio::test]
async fn task_review_boundary_agent_restart_retries_readiness_before_one_prompt() {
    use orbit_proto::instance_check::Commit;
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (_, instance) = feedback_task(&s, &github).await;
        let agent = s.bus.agent().unwrap();
        let before = agent.runs().len();
        let call = rpc::TaskTurn {
            instance_id: instance as u64,
            request_id: uuid::Uuid::now_v7(),
            target: rpc::TaskTurnTarget::Review {
                target: Box::new(rpc::TaskTurnTarget::Existing {
                    thread_id: "mcp:review:reviewer".into(),
                }),
                commit: Commit::parse(MOVED).unwrap(),
                base: Commit::parse(BASE),
                round: Commit::parse(HEAD),
                repair: Commit::parse(PENDING),
                target_branch: Some("main".into()),
                supersedes: None,
            },
            prompt: format!("Independently review {MOVED}"),
            agent_home_files: Vec::new(),
        };
        agent.fail_next_calls_with_no_responders(1);
        let accepted = crate::conn_relay::turn(&s, &call).await.unwrap();
        assert_eq!(accepted.run_id, call.request_id.to_string());
        let runs = agent.runs();
        let observed = &runs[before..];
        assert_eq!(observed.len(), 2);
        assert_eq!(observed[0].kind, rpc::kind::TASK_REVIEW_READY);
        assert_eq!(observed[1].kind, rpc::kind::TASK_TURN);
        assert_eq!(observed[1].params["target"]["repair"], PENDING);
    })
    .await;
}

/// A node that was away during a rollout still holds the withdrawn set, and its own Agent finds that set complete.
#[tokio::test]
async fn a_new_agent_waits_until_a_returning_node_holds_the_approved_clis() {
    use orbit_proto::provider_cli::{ApprovedSet, Report};
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (_, instance) = feedback_task(&s, &github).await;
        db::sql("UPDATE nodes SET platform = 'linux' WHERE name = ?1")
            .unwrap()
            .bind(BUILD_NODE)
            .update()
            .await
            .unwrap();
        let holds = |set: &ApprovedSet| {
            let report = Report {
                approved: Some(set.digest()),
                held: Some(Box::new(set.clone())),
                active: set.versions(),
                ..Report::default()
            };
            let state = json!({"node": BUILD_NODE, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "s",
                "role_settings": orbit_proto::RoleSettings::default().digest(), "provider_clis": report});
            s.node_states.record(serde_json::from_value(state).unwrap(), Utc::now());
        };
        let turn = async |target| {
            let call = rpc::TaskTurn {
                instance_id: instance as u64,
                request_id: uuid::Uuid::now_v7(),
                target,
                prompt: REQUEST.into(),
                agent_home_files: Vec::new(),
            };
            crate::conn_relay::turn(&s, &call).await.map(|_| ()).map_err(|e| e.message)
        };
        let model = || rpc::TaskTurnModel { instance_id: "codex".into(), model: "gpt-9-sol".into(), effort: None };
        let new = || rpc::TaskTurnTarget::New { title: "Implementer agent".into(), model: model() };
        let configure = || rpc::TaskTurnTarget::Configure { thread_id: "implementer".into(), model: model() };
        let agent = s.bus.agent().unwrap();
        let before = agent.runs().len();

        let mut withdrawn = ApprovedSet::core();
        withdrawn.claude.version = "0.0.1".into();
        holds(&withdrawn);
        for target in [new(), configure()] {
            let error = turn(target).await.unwrap_err();
            assert!(error.starts_with("conn.provider_cli_missing:"), "{error}");
        }
        assert_eq!(agent.runs().len(), before, "nothing reached the node");
        turn(rpc::TaskTurnTarget::Existing { thread_id: "implementer".into() }).await.unwrap();

        holds(&ApprovedSet::core());
        for target in [new(), configure()] {
            turn(target).await.unwrap();
        }
    })
    .await;
}

async fn feedback_task(s: &TestState, github: &MockGitHub) -> (i64, i64) {
    let [(task, instance), ..] = group(s, github, Some(SECRET)).await;
    build_node_online(s).await;
    awaiting_feedback(task, instance, 61).await;
    (task, instance)
}

/// The three published tasks of [`group`] for pull requests 61 to 63, each awake on the build node and waiting on its
/// approved published head, so GitHub feedback can start its round.
pub(super) async fn feedback_group(s: &TestState, github: &MockGitHub) -> [(i64, i64); 3] {
    let tasks = group(s, github, Some(SECRET)).await;
    build_node_online(s).await;
    for (number, &(task, instance)) in (61..).zip(&tasks) {
        awaiting_feedback(task, instance, number).await;
    }
    tasks
}

pub(super) async fn build_node_online(s: &TestState) {
    let node = s.bus.agent().unwrap();
    db::record_seal_key(BUILD_NODE, &node.seal_key(BUILD_NODE))
        .await
        .unwrap();
    assert!(
        crate::presence::test_seen(BUILD_NODE, "0.1.0", Utc::now())
            .await
            .unwrap()
    );
}

pub(super) async fn awaiting_feedback(task: i64, instance: i64, number: u64) {
    let now = Utc::now();
    db::conn::reserve(instance, BUILD_NODE, "127.0.0.1", (3800, 3999), now)
        .await
        .unwrap();
    db::conn::set_environment_id(instance, &format!("factory-feedback-{number}"), now)
        .await
        .unwrap();
    instances::set_container(
        instance,
        &format!("instance-fixture-{number}"),
        "10.44.0.42",
        &format!("{BRANCH}-{number}"),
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
            "step": {"Approved": HEAD}
        }).to_string())
        .statement().await.unwrap();
}

pub(super) fn conversation(number: u64, reviewer: u64, body: &str) -> Value {
    json!({
        "action": "created",
        "sender": {"id": 91},
        "issue": {"number": number, "pull_request": {"url": format!("https://api.github.com/repos/{REPO}/pulls/{number}")}},
        "comment": {"id": 70, "user": {"id": reviewer}, "body": body,
            "html_url": format!("https://github.com/{REPO}/pull/{number}#issuecomment-70")}
    })
}

pub(super) async fn repairs(s: &TestState, task: i64) -> Vec<Value> {
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["subtasks"], json!([]));
    db::sql("SELECT f.source,f.brief,f.completed_at IS NOT NULL, f.source IS json_extract(w.state,'$.feedback_source'), f.subtask_id
 FROM task_feedback_fixups f LEFT JOIN task_workflows w ON f.task_id=w.task_id WHERE f.task_id=?1 ORDER BY f.rowid")
 .unwrap().bind(task).select().await.unwrap().iter().map(|r|{
 assert!(r.try_get::<Option<i64>>(4).unwrap().is_none());
 json!({"source":r.try_get::<String>(0).unwrap(),"brief":r.try_get::<Option<String>>(1).unwrap(),"completed":r.try_get::<bool>(2).unwrap(),"current":r.try_get::<bool>(3).unwrap()})
 }).collect()
}

#[tokio::test]
async fn tasks_webhook_withdraws_queued_pr_and_waits_for_a_new_checked_reviewed_green_head() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        let green = completed_check("check_suite", 61, HEAD);
        accepted(&s, "check_suite", &green, "scheduled").await;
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
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1);
        assert_eq!(work[0]["current"], true);
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(brief.contains(REQUEST) && brief.contains("#issuecomment-70"));

        accepted(&s, "check_suite", &green, "ignored").await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let blocked = run(&app, &*queue, task, 61).await;
        assert_eq!(blocked.error_code.as_deref(), Some("tasks.pr_merge.review_required"));
        let receipt = |head| json!({"candidate_commit": head, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Checked the fix"});
        observe(&s, instance, "implementer", receipt(HEAD)).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Failed);
        assert!(!s.bus.agent().unwrap().runs().iter().any(|run| run.kind == action::INSTANCE_CHECK));

        s.bus.agent().unwrap().hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", receipt(MOVED)).await;
        let check = operations("tasks.check").await.into_iter().find(|op| op.id != check.id).unwrap();
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        let moved = completed_check("check_suite", 61, MOVED);
        flagged_publication(&app,&s,task).await;
        park_refused(&app,task,instance).await;
        landed_draft(task,&github).await;
        accepted(&s, "check_suite", &moved, "ignored").await;
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [], "title": "Fix checkout", "body": "Reviewed"
        })).await;
        // The approval receipt triggers a background refresh; let it settle while CI is still pending
        // so it cannot race ahead of the explicit check_suite delivery once `moved_green` flips true.
        crate::extensions::settle_background().await;
        accepted(&s, "check_suite", &moved, "ignored").await;
        assert_eq!(repairs(&s, task).await[0]["completed"], false);
        github.lock().unwrap().moved_green = true;
        accepted(&s, "check_suite", &moved, "scheduled").await;
        assert_eq!(repairs(&s, task).await[0]["completed"], true);
        assert_eq!(github.lock().unwrap().ready_calls,1);
        let op = operations("tasks.pr_merge").await.into_iter().find(|op| op.id != initial.id && op.id != blocked.id).unwrap();
        assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        assert_eq!(github.lock().unwrap().queued, [61]);
        accepted(&s, "issue_comment", &feedback, "ignored").await;
        assert_eq!(github.lock().unwrap().queued, [61]);
    }).await;
}

#[tokio::test]
async fn tasks_webhook_accepts_only_actionable_feedback_from_trusted_accounts_on_task_prs() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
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
        assert!(repairs(&s, task).await.is_empty());
        assert!(s.bus.agent().unwrap().runs().is_empty());

        accepted(&s, "pull_request_review", &review("changes_requested", HEAD), "scheduled").await;
        let inline = json!({
            "action": "created", "pull_request": {"number": 61, "head": {"sha": HEAD}},
            "comment": {"id": 70, "commit_id": HEAD, "user": {"id": 91}, "body": command,
                "html_url": format!("https://github.com/{REPO}/pull/61#discussion_r70"), "path": "src/git.rs", "line": 12}
        });
        accepted(&s, "pull_request_review_comment", &inline, "scheduled").await;
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 2);
        assert_eq!(work[0]["current"], true);
        assert_eq!(work[1]["current"], false);
        assert!(work[1]["brief"].as_str().unwrap().contains("src/git.rs:12"));
        assert!(operations("tasks.pr_merge").await.is_empty());
    }).await;
}

/// A signed check delivery and trusted `/fix` feedback on task pull request 61 of [`feedback_task`]. Each check event on
/// the published head reads its runs and statuses once, so a second consumer would show as a second pair of reads.
async fn task_reactions_run_once(app: &Application, s: &TestState, github: &MockGitHub, task: i64) {
    let reads = github.lock().unwrap().ci_reads;
    accepted(
        s,
        "check_suite",
        &completed_check("check_suite", 61, HEAD),
        "ignored",
    )
    .await;
    assert_eq!(
        github.lock().unwrap().ci_reads,
        reads + 2,
        "one consumer reads the head's CI once"
    );

    let feedback = conversation(61, 91, &format!("/fix {REQUEST}"));
    accepted(s, "issue_comment", &feedback, "scheduled").await;
    let dispatches = operations("tasks.feedback_dispatch").await;
    assert_eq!(
        dispatches.len(),
        1,
        "one consumer dispatches the round once"
    );
    assert_eq!(
        settled(app, dispatches[0].id, task).await.status,
        db::Status::Succeeded
    );
    // A redelivery records nothing new; its retried dispatch sends no second turn.
    accepted(s, "issue_comment", &feedback, "ignored").await;
    for op in operations("tasks.feedback_dispatch").await {
        assert_eq!(
            settled(app, op.id, task).await.status,
            db::Status::Succeeded
        );
    }
    let work = repairs(s, task).await;
    assert_eq!(work.len(), 1);
    assert_eq!(work[0]["current"], true);
    let turns = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .iter()
        .filter(|run| run.kind == rpc::kind::TASK_TURN)
        .count();
    assert_eq!(turns, 1, "the fix-up round sends one turn");
}

#[tokio::test]
async fn task_webhook_reactions_run_once_with_auto_merge_off() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), feedback_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = feedback_task(&s, &github).await;
        assert_eq!(
            patch_project(&s, json!({"auto_merge": "off"})).await.0,
            StatusCode::OK
        );
        // One schedule for the pull request reconciliation, observation and maintenance alike.
        let tasks = crate::extensions::registry().find("tasks").unwrap();
        assert_eq!(tasks.scheduled_work().len(), 5);
        task_reactions_run_once(&app, &s, &github, task).await;
        // The Project admits no pull request to the merge queue.
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.auto_merge_off"
        );
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert!(github.lock().unwrap().queued.is_empty());
    })
    .await;
}

/// `task:request-changes` with `request_id` on task `task`, bound to the fixture's published head. It still carries the
/// deprecated approval identifier the hosted Tasks panel sends, which is ignored.
async fn request_changes(s: &TestState, task: i64, request_id: &str) -> (StatusCode, Value) {
    request_changes_with(s, task, request_id, HEAD, REQUEST).await
}

async fn request_changes_with(
    s: &TestState,
    task: i64,
    request_id: &str,
    head: &str,
    feedback: &str,
) -> (StatusCode, Value) {
    let body = json!({"head_sha": head, "review_approval_id": "a1", "feedback": feedback, "request_id": request_id});
    call(
        s,
        Method::POST,
        &format!("/api/v1/tasks/{task}/request-changes"),
        Some(body),
    )
    .await
}

async fn corrections(s: &TestState, task: i64) -> Value {
    let (status, body) = call(s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["corrections"].clone()
}

#[tokio::test]
async fn task_request_changes_on_a_published_pr_checks_and_dequeues_it_live_then_runs_a_fixup_round()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), waking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        db::sql("UPDATE task_workflows SET state = json_set(state, '$.review_approval_id', 'a1') WHERE task_id = ?1")
            .unwrap().bind(task).statement().await.unwrap();
        instances::set_power(instance, instances::power::ASLEEP, Utc::now()).await.unwrap();
        let request = "0195e6a0-0000-7000-8000-0000000000a1";

        // A pull request GitHub closed, merged or moved since its recorded publication takes no round.
        type Change = fn(&mut Value);
        let cases: [(Change, Change, &str); 3] = [
            (|pull| pull["state"] = json!("closed"), |pull| pull["state"] = json!("open"), "tasks.pull_request_not_open"),
            (
                |pull| {
                    pull["state"] = json!("closed");
                    pull["merged"] = json!(true);
                    pull["merged_at"] = json!("2026-12-15T00:00:00Z");
                },
                |pull| {
                    pull["state"] = json!("open");
                    pull["merged"] = json!(false);
                    pull["merged_at"] = Value::Null;
                },
                "tasks.pull_request_not_open",
            ),
            (|pull| pull["head"]["sha"] = json!(MOVED), |pull| pull["head"]["sha"] = json!(HEAD), "tasks.head_moved"),
        ];
        for (change, undo, expected) in cases {
            change(github.lock().unwrap().pulls.get_mut(&61).unwrap());
            let (status, body) = request_changes(&s, task, request).await;
            assert_eq!((status, code(&body)), (StatusCode::CONFLICT, expected), "{body}");
            undo(github.lock().unwrap().pulls.get_mut(&61).unwrap());
        }
        // A head that is not the published one is stale before GitHub is asked.
        let (status, body) = request_changes_with(&s, task, request, MOVED, REQUEST).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.head_moved"), "{body}");
        // A queued pull request that GitHub will not dequeue records nothing, so the same request_id can retry.
        {
            let mut github = github.lock().unwrap();
            github.queued = vec![61];
            github.dequeue_fails = true;
        }
        let (status, body) = request_changes(&s, task, request).await;
        assert_eq!((status, code(&body)), (StatusCode::SERVICE_UNAVAILABLE, "tasks.github_unavailable"), "{body}");
        assert_eq!(corrections(&s, task).await, json!([]));
        assert!(repairs(&s, task).await.is_empty());
        assert!(operations("tasks.request_changes").await.is_empty());
        github.lock().unwrap().dequeue_fails = false;

        let (status, body) = request_changes(&s, task, request).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert!(github.lock().unwrap().queued.is_empty());
        let op = operations("tasks.request_changes").await.remove(0);
        assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        let (status, replay) = request_changes(&s, task, request).await;
        assert_eq!((status, &replay["data"]["id"]), (StatusCode::ACCEPTED, &body["data"]["id"]), "{replay}");
        // The same request_id with another feedback or head is a conflict, not a second round.
        for (head, feedback) in [(HEAD, "Something else."), (MOVED, REQUEST)] {
            let (status, conflict) = request_changes_with(&s, task, request, head, feedback).await;
            assert_eq!((status, code(&conflict)), (StatusCode::CONFLICT, "tasks.idempotency_conflict"), "{conflict}");
        }
        // The round wakes the sleeping copy, then sends the fix-up turn, as trusted GitHub feedback does.
        for _ in 0..200 {
            if !runs(&s, rpc::kind::TASK_TURN).is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(runs(&s, action::INSTANCE_WAKE).len(), 1);
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 1);
        assert_eq!(repairs(&s, task).await[0]["source"], "correction:1");
        assert_eq!(corrections(&s, task).await[0]["outcome"], "in_progress");

        // Trusted feedback arrives meanwhile: the correction's own approval still records its candidate.
        let feedback = conversation(61, 91, &format!("/fix {REQUEST} Also log it."));
        accepted(&s, "issue_comment", &feedback, "scheduled").await;
        let receipt = json!({"candidate_commit": MOVED, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Checked the fix"});
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", receipt).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        flagged_publication(&app,&s,task).await;
        park_refused(&app,task,instance).await;
        landed_draft(task,&github).await;
        let queue=app.resolve::<dyn TaskMergeQueue>().await;
        queue.task_published(task).await.unwrap();
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [], "title": "Fix checkout", "body": "Reviewed"
        })).await;
        github.lock().unwrap().moved_green=true;
        queue.task_published(task).await.unwrap();
        let work = repairs(&s, task).await;
        assert_eq!(work[0]["completed"], true);
        assert_eq!(work[1]["current"], true);
        let recorded = corrections(&s, task).await;
        assert_eq!((&recorded[0]["outcome"], &recorded[0]["candidate_commit"]), (&json!("approved"), &json!(MOVED)));
        // The round names its head, never an approval.
        assert_eq!((&recorded[0]["head_sha"], &recorded[0]["review_approval_id"]), (&json!(HEAD), &Value::Null));
        assert_eq!(recorded.as_array().unwrap().len(), 1);

        // After the pull request advanced, the identical retry still answers the original Operation and records nothing.
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        let (status, replay) = request_changes(&s, task, request).await;
        assert_eq!((status, &replay["data"]["id"]), (StatusCode::ACCEPTED, &body["data"]["id"]), "{replay}");
        assert_eq!(corrections(&s, task).await.as_array().unwrap().len(), 1);
        assert_eq!(operations("tasks.request_changes").await.len(), 1);
    }).await;
}

/// A node that takes the red CI round's implementer turn.
pub(super) fn red_ci_node_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
        rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
        rpc::kind::TASK_TURN => {
            assert!(
                params["prompt"]
                    .as_str()
                    .unwrap()
                    .contains("lint (failure)")
            );
            Ok(json!({"thread_id": "implementer", "run_id": params["request_id"]}))
        }
        rpc::kind::TASK_METRICS => Ok(json!({"usage":{"Err":""}, "line_diff":{"Err":""}})),
        _ => panic!("unexpected order {kind}"),
    }
}

pub(super) fn check_run(head: &str, conclusion: &str) -> Value {
    json!({
        "action": "completed",
        "check_run": {"head_sha": head, "conclusion": conclusion, "pull_requests": [{"number": 61}]}
    })
}

/// A published task with `auto_merge` off, so a green check admits nothing to the queue.
pub(super) async fn red_ci_task(s: &TestState, github: &MockGitHub) -> i64 {
    let (task, _) = feedback_task(s, github).await;
    assert_eq!(
        patch_project(s, json!({"auto_merge": "off"})).await.0,
        StatusCode::OK
    );
    task
}

#[tokio::test]
async fn red_ci_on_a_published_head_starts_one_round_once_every_check_settled() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;

        // All green, then a failure while another run still works: nothing starts.
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, HEAD),
            "ignored",
        )
        .await;
        github.lock().unwrap().actions = vec![
            ("lint", "completed", Some("failure")),
            ("test", "in_progress", None),
        ];
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        assert!(repairs(&s, task).await.is_empty());

        // The failed run ended first and the last one passes: the suite's completion still starts the round, once.
        github.lock().unwrap().actions = vec![
            ("lint", "completed", Some("failure")),
            ("test", "completed", Some("success")),
        ];
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, HEAD),
            "scheduled",
        )
        .await;
        for op in operations("tasks.feedback_dispatch").await {
            assert_eq!(
                settled(&app, op.id, task).await.status,
                db::Status::Succeeded
            );
        }
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1);
        assert_eq!(work[0]["source"], format!("checks:{HEAD}"));
        let brief = work[0]["brief"].as_str().unwrap();
        assert!(
            brief.contains("lint (failure)") && !brief.contains("test ("),
            "{brief}"
        );
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 1);
        // The same head redelivered, green or red, sends nothing again.
        accepted(
            &s,
            "check_suite",
            &completed_check("check_suite", 61, HEAD),
            "ignored",
        )
        .await;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        assert_eq!(operations("tasks.feedback_dispatch").await.len(), 1);
        assert_eq!(repairs(&s, task).await.len(), 1);
        // Feedback from an account outside the allowlist still needs trust.
        accepted(
            &s,
            "issue_comment",
            &conversation(61, 77, "/fix Rename it."),
            "ignored",
        )
        .await;
        assert_eq!(repairs(&s, task).await.len(), 1);
    })
    .await;
}

#[tokio::test]
async fn red_ci_starts_nothing_on_a_held_task_and_flags_review_limit_after_two_rounds() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().actions = vec![("lint", "completed", Some("failure"))];
        let set = |sql: &'static str| async move {
            db::sql(sql).unwrap().bind(task).statement().await.unwrap();
        };

        // An operator hold, or a conflicted head, starts no red CI round.
        set("UPDATE tasks SET attention_reason = 'publish_failed', attention_since = '2026-12-18 00:00:00+00:00' WHERE id = ?1").await;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1").await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        let (status, body) = deliver(&s, "check_run", &check_run(HEAD, "failure"), true).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = Value::Null;
        assert!(repairs(&s, task).await.is_empty());
        assert!(operations("tasks.feedback_dispatch").await.is_empty());

        // An interactive task still being edited before `task:finish`, or with no interactive state yet, takes no
        // automatic red CI round, and its queued pull request stays queued.
        github.lock().unwrap().queued = vec![61];
        set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1").await;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        set("UPDATE task_workflows SET state = json_set(state, '$.interactive', json('{\"turns\": 1}')) WHERE task_id = ?1").await;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        set("UPDATE task_workflows SET state = json_remove(state, '$.interactive') WHERE task_id = ?1").await;
        set("UPDATE tasks SET mode = NULL WHERE id = ?1").await;
        assert!(repairs(&s, task).await.is_empty());
        assert_eq!(github.lock().unwrap().queued, vec![61]);
        // Neither does a task under an operator hold, whose queued pull request also stays queued.
        set("UPDATE tasks SET attention_reason = 'publish_failed', attention_since = '2026-12-18 00:00:00+00:00' WHERE id = ?1").await;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1").await;
        assert_eq!(github.lock().unwrap().queued, vec![61]);
        github.lock().unwrap().queued.clear();

        // GitHub refuses to take the queued pull request out of the queue: nothing is recorded, and a later event
        // starts the round once the withdrawal works.
        {
            let mut github = github.lock().unwrap();
            github.queued = vec![61];
            github.dequeue_fails = true;
        }
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        assert!(repairs(&s, task).await.is_empty());
        let recorded = db::sql("SELECT COUNT(*) FROM task_feedback_fixups WHERE task_id = ?1")
            .unwrap().bind(task).scalar::<i64>().await.unwrap();
        assert_eq!(recorded, Some(0));
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "waiting_for_review", "{shown}");
        github.lock().unwrap().dequeue_fails = false;
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "scheduled").await;
        assert!(github.lock().unwrap().queued.is_empty());
        for op in operations("tasks.feedback_dispatch").await {
            assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        }
        assert_eq!(repairs(&s, task).await.len(), 1);
        // Start over on the same head with two earlier red CI rounds on other heads.
        set("DELETE FROM task_feedback_fixups WHERE task_id = ?1").await;
        set("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1").await;

        // After two red CI rounds the next red head flags review_limit instead of a third round.
        for head in [PENDING, WRONG_CHECK] {
            db::sql("INSERT INTO task_feedback_fixups (task_id,source,completed_at) VALUES (?1,?2,'2026-12-18 00:00:00+00:00')")
                .unwrap().bind(task).bind(format!("checks:{head}")).statement().await.unwrap();
        }
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"]["reason"], "review_limit", "{shown}");
        assert!(shown["data"]["attention"]["message"].as_str().unwrap().contains("lint (failure)"));
        assert_eq!(repairs(&s, task).await.len(), 2);
        assert_eq!(operations("tasks.feedback_dispatch").await.len(), 1);
    }).await;
}

#[tokio::test]
async fn red_ci_on_a_finished_interactive_task_runs_its_round_on_the_task_and_flags_check_failed_after_three_rounds()
 {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), red_ci_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        github.lock().unwrap().actions = vec![("lint", "completed", Some("failure"))];
        let set = |sql: &'static str| async move {
            db::sql(sql).unwrap().bind(task).statement().await.unwrap();
        };
        // `task:finish` handed the interactive candidate to delivery: it is delivered exactly as an automated task.
        set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1").await;
        db::sql("UPDATE task_workflows SET state = json_set(state, '$.interactive', json(?2)) WHERE task_id = ?1")
            .unwrap().bind(task).bind(json!({"turns": 1, "finished_commit": HEAD}).to_string())
            .statement().await.unwrap();

        // Red CI leaves the merge queue and starts one fix-up round on the published head, on the task itself: an
        // interactive task never has subtasks.
        github.lock().unwrap().queued = vec![61];
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "scheduled").await;
        assert!(github.lock().unwrap().queued.is_empty());
        for op in operations("tasks.feedback_dispatch").await {
            assert_eq!(settled(&app, op.id, task).await.status, db::Status::Succeeded);
        }
        assert_eq!(repairs(&s, task).await.len(), 1);
        let fixup = db::sql("SELECT subtask_id IS NULL AND completed_at IS NULL FROM task_feedback_fixups WHERE task_id = ?1 AND source = ?2")
            .unwrap().bind(task).bind(format!("checks:{HEAD}")).scalar::<bool>().await.unwrap();
        assert_eq!(fixup, Some(true));
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 1);
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["status"], "running", "{shown}");
        assert_eq!(shown["data"]["mode"], "interactive", "{shown}");
        // The round keeps the finished interactive state, so its later rounds are not mistaken for editing.
        let finished = db::sql("SELECT json_extract(state, '$.interactive.finished_commit') FROM task_workflows WHERE task_id = ?1")
            .unwrap().bind(task).scalar::<String>().await.unwrap();
        assert_eq!(finished.as_deref(), Some(HEAD));

        // Start over on the same head with three earlier red CI rounds on other heads.
        set("DELETE FROM task_feedback_fixups WHERE task_id = ?1").await;
        set("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1").await;
        db::sql("UPDATE task_workflows SET state = json_set(state, '$.step', json(?2)) WHERE task_id = ?1")
            .unwrap().bind(task).bind(json!({"Approved": HEAD}).to_string())
            .statement().await.unwrap();
        for head in [PENDING, WRONG_CHECK, BASE] {
            db::sql("INSERT INTO task_feedback_fixups (task_id, source, subtask_id, completed_at) VALUES (?1, ?2, NULL, '2026-12-18 00:00:00+00:00')")
                .unwrap().bind(task).bind(format!("checks:{head}")).statement().await.unwrap();
        }
        // The next red head flags check_failed instead of a fourth round, as on an automated task.
        accepted(&s, "check_run", &check_run(HEAD, "failure"), "ignored").await;
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/tasks/{task}"), None).await;
        assert_eq!(shown["data"]["attention"]["reason"], "check_failed", "{shown}");
        assert!(shown["data"]["attention"]["message"].as_str().unwrap().contains("lint (failure)"));
        assert_eq!(repairs(&s, task).await.len(), 3);
        assert_eq!(operations("tasks.feedback_dispatch").await.len(), 1);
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
    crate::api::tests::task_settled(&s.app, task).await;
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
    let app = merge_app_with(Arc::clone(&github), waking_node_order, Some(TRUSTED));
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
    let app = merge_app_with(Arc::clone(&github), failing_wake_node_order, Some(TRUSTED));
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
    let app = merge_app_with(Arc::clone(&github), waking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        instances::set_power(instance, instances::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(action::INSTANCE_WAKE);
        // Like GitHub, each delivery gives up when the Hub does not answer in time.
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
        let work = repairs(&s, task).await;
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
        let receipt = json!({"candidate_commit": MOVED, "check_results": [], "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verification_summary": "Fixed"});
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_SLEEP_FROZEN);
        observe(&s, instance, "implementer", receipt).await;
        let check = operations("tasks.check").await.remove(0);
        assert_eq!(settled(&app, check.id, task).await.status, db::Status::Succeeded);
        flagged_publication(&app,&s,task).await;
        park_refused(&app,task,instance).await;
        landed_draft(task,&github).await;
        let queue=app.resolve::<dyn TaskMergeQueue>().await;
        queue.task_published(task).await.unwrap();
        observe(&s, instance, "mcp:review:reviewer", json!({
            "commit": MOVED, "objective_evidence":[{"id":"tests","evidence":"Checked changes"}],"verdict": "approved", "blocking_findings": [], "title": "Fix checkout", "body": "Reviewed"
        })).await;
        github.lock().unwrap().moved_green=true;
        queue.task_published(task).await.unwrap();
        let work = repairs(&s, task).await;
        assert_eq!(work[0]["completed"], true);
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

/// The Hub's start parks the waiting task, and the node holds its freeze-only sleep until the test releases it.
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
    let app = merge_app_with(Arc::clone(&github), parking_node_order, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        park_held(&s, instance).await;

        // Like GitHub, each delivery gives up when the Hub does not answer in time; the park holds no task lock.
        let patient = Duration::from_secs(3);
        let fix = fix_comment(70, &format!("/fix {REQUEST} During the park."));
        let answered =
            tokio::time::timeout(patient, deliver(&s, "issue_comment", &fix, true)).await;
        assert_eq!(
            answered.expect("the /fix delivery was answered").0,
            StatusCode::ACCEPTED
        );
        let green = completed_check("check_suite", 61, HEAD);
        let (status, body) =
            tokio::time::timeout(patient, deliver(&s, "check_suite", &green, true))
                .await
                .expect("the check_suite delivery was answered");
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
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 1, "{work:?}");
        assert_eq!(work[0]["current"], true);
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
    let app = merge_app_with(Arc::clone(&github), parking_node_order, Some(TRUSTED));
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

/// Model the successful Hub push at the boundary of this fixture's missing bundle store.
async fn landed_draft(task: i64, github: &MockGitHub) {
    {
        let mut gh = github.lock().unwrap();
        let pull = gh.pulls.get_mut(&61).unwrap();
        pull["head"]["sha"] = json!(MOVED);
        pull["draft"] = json!(true);
        pull["mergeable"] = json!(true);
    }
    publication(task, 61, MOVED).await;
    db::sql("UPDATE tasks SET attention_reason=NULL,attention_since=NULL WHERE id=?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    managed_draft(task, MOVED, DraftReview::Pending).await;
}

fn fixup_conflict_node(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        action::INSTANCE_TASK_MERGE_BASE => {
            assert_eq!(params["commit"], MOVED);
            assert_eq!(params["base"], BASE);
            Ok(Value::Null)
        }
        action::INSTANCE_CHECK if params["candidate_commit"] == PENDING => {
            assert_eq!(params["merge_round"]["head"], MOVED);
            assert_eq!(params["merge_round"]["base"], BASE);
            Ok(json!({"exit_code":0,"output":""}))
        }
        rpc::kind::TASK_TURN if params["target"]["commit"] == PENDING => {
            assert_eq!(params["target"]["base"], BASE);
            assert_eq!(params["target"]["round"], HEAD);
            assert!(params["target"]["target"]["thread_id"].is_null());
            let prompt = params["prompt"].as_str().unwrap();
            assert!(prompt.contains(REQUEST) && prompt.contains(MOVED) && prompt.contains(BASE));
            Ok(json!({"thread_id":"mcp:review:repaired","run_id":params["request_id"]}))
        }
        _ => feedback_node_order(kind, params),
    }
}

pub(super) async fn checked_publication(
    app: &Application,
    s: &TestState,
    task: i64,
    instance: i64,
    head: &str,
) {
    s.bus
        .agent()
        .unwrap()
        .hold_kind(action::INSTANCE_SLEEP_FROZEN);
    observe(s, instance, "implementer", json!({
        "candidate_commit":head, "check_results":[], "verification_summary":"Delivered the requested fix",
        "objective_evidence":[{"id":"tests","evidence":"Checked changes"}]
    })).await;
    let check = operations("tasks.check").await[0].id;
    assert_eq!(
        settled(app, check, task).await.status,
        db::Status::Succeeded
    );
    flagged_publication(app, s, task).await;
    park_refused(app, task, instance).await;
}

/// An objective that needs hosted CI: the review of a published draft starts while CI is pending, also on a draft an
/// earlier Hub saved with an unsent reviewer. Its verdict waits for verified green jobs to make the draft Ready, or
/// returns its findings at once.
async fn hosted_draft_reviewed_beside_ci(approves: bool) {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), fixup_conflict_node, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        assert_eq!(patch_project(&s, json!({"auto_merge":"off"})).await.0, StatusCode::OK);
        db::sql("UPDATE tasks SET objectives=json_set(objectives,'$[0].requires_hosted_ci',json('true')) WHERE id=?1")
            .unwrap().bind(task).statement().await.unwrap();
        accepted(&s, "issue_comment", &fix_comment(70, &format!("/fix {REQUEST}")), "scheduled").await;
        crate::api::tests::task_settled(&app, task).await;
        checked_publication(&app, &s, task, instance, MOVED).await;
        landed_draft(task, &github).await;
        db::sql("UPDATE task_workflows SET state=json_set(state,'$.review.draft.needs_evidence',json('true')) WHERE task_id=?1")
            .unwrap().bind(task).statement().await.unwrap();
        // Actions still runs on the head.
        reconcile::tick().await;
        crate::extensions::settle_background().await;
        let turns = runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[1]["target"]["commit"], MOVED);
        let verdict = if approves {
            json!({"commit":MOVED, "verdict":"approved", "blocking_findings":[], "title":"Fix", "body":"Reviewed",
                "objective_evidence":[{"id":"tests","evidence":"Checked changes"}]})
        } else {
            json!({"commit":MOVED, "verdict":"changes_requested",
                "blocking_findings":[{"category":"regression","description":"Handle empty checkout paths."}]})
        };
        observe(&s, instance, "mcp:review:reviewer", verdict).await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, task).await;
        reconcile::tick().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        let turns = runs(&s, rpc::kind::TASK_TURN);
        if !approves {
            assert_eq!(turns.len(), 3, "the findings do not wait for CI");
            assert!(turns[2]["prompt"].as_str().unwrap().contains("Handle empty checkout paths."));
            return;
        }
        assert_eq!(turns.len(), 2);
        // Green without an Actions job of this head keeps the draft.
        let refresh = async || {
            reconcile::tick().await;
            crate::extensions::settle_background().await;
        };
        {
            let mut gh = github.lock().unwrap();
            gh.check_page = Some(json!({"total_count":0,"check_runs":[]}));
            gh.status_page = Some(json!({"sha":MOVED,"total_count":1,"statuses":[{"context":"test","state":"success"}]}));
        }
        refresh().await;
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
        {
            let mut gh = github.lock().unwrap();
            gh.check_page = None;
            gh.status_page = None;
            gh.moved_green = true;
            gh.actions = vec![("verify","completed",Some("success"))];
            gh.logs.insert("verify", Ok("verified".into()));
        }
        refresh().await;
        assert_eq!(github.lock().unwrap().ready_calls, 1);
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 2, "no second review");
    })
    .await;
}

#[tokio::test]
async fn hosted_draft_approved_before_ci_becomes_ready_on_verified_green_without_a_second_review() {
    hosted_draft_reviewed_beside_ci(true).await;
}

#[tokio::test]
async fn hosted_draft_rejected_before_ci_returns_findings_at_once() {
    hosted_draft_reviewed_beside_ci(false).await;
}

async fn conflicted_fixup(correction: bool) {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), fixup_conflict_node, Some(TRUSTED));
    app.scope(async || {
        let s = state(&app).await;
        let (task, instance) = feedback_task(&s, &github).await;
        assert_eq!(patch_project(&s, json!({"auto_merge":"off"})).await.0, StatusCode::OK);
        let source = if correction {
            let (status, body) = request_changes(&s, task, "0195e6a0-0000-7000-8000-0000000000a1").await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let op = operations("tasks.request_changes").await[0].id;
            assert_eq!(settled(&app, op, task).await.status, db::Status::Succeeded);
            "correction:1"
        } else {
            accepted(&s, "issue_comment", &fix_comment(70, &format!("/fix {REQUEST}")), "scheduled").await;
            crate::api::tests::task_settled(&app, task).await;
            "issue_comment:70"
        };
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        checked_publication(&app, &s, task, instance, MOVED).await;
        landed_draft(task, &github).await;
        queue.task_published(task).await.unwrap();
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 2);

        // A live reviewer owns this turn. Even repeated conflicts cannot
        // send another turn until its receipt arrives.
        {
            let mut gh = github.lock().unwrap();
            gh.pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
            gh.required_checks = vec![json!({"context":"Required checks","app_id":15368})];
            gh.check_page = Some(json!({"total_count":0,"check_runs":[]}));
            gh.ci_reads = 0;
        }
        let sync = pull_event("synchronize", 61, MOVED, false);
        accepted(&s, "pull_request", &sync, "ignored").await;
        queue.task_published(task).await.unwrap();
        assert!(operations("tasks.resolve_conflicts").await.is_empty());
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 2);
        let approval = |head: &str| json!({"commit":head, "verdict":"approved","blocking_findings":[],
            "objective_evidence":[{"id":"tests","evidence":"Verified changes"}],"title":"Fix checkout","body":"Reviewed"});
        observe(&s, instance, "mcp:review:reviewer", approval(MOVED)).await;
        crate::extensions::settle_background().await;
        crate::api::tests::task_settled(&app, task).await;
        assert_eq!(operations("tasks.resolve_conflicts").await.len(), 1);
        assert_eq!(github.lock().unwrap().ci_reads, 0);
        accepted(&s, "pull_request", &sync, "ignored").await;
        reconcile::tick().await;
        let turns = runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), 3);
        let prompt = turns[2]["prompt"].as_str().unwrap();
        assert!(prompt.contains(REQUEST) && prompt.contains(MOVED) && prompt.contains(BASE));
        assert_eq!(runs(&s, action::INSTANCE_TASK_MERGE_BASE).len(), 1);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        let later = fix_comment(71, &format!("/fix {REQUEST} Then log it."));
        accepted(&s, "issue_comment", &later, "scheduled").await;
        accepted(&s, "issue_comment", &later, "ignored").await;
        crate::api::tests::task_settled(&app, task).await;
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 3);
        checked_publication(&app, &s, task, instance, PENDING).await;
        let path = format!("/api/v1/tasks/{task}/resolve-conflicts");
        // The retry may push only over MOVED. The fixture refuses export.
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, retry, task).await.status, db::Status::Failed);
        let work = repairs(&s, task).await;
        assert_eq!(work[0]["source"], source);
        assert_eq!(work[0]["current"], true);
        assert!(work.iter().all(|w| w["completed"] == false));
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 3);
        {
            let mut gh = github.lock().unwrap();
            let pull = gh.pulls.get_mut(&61).unwrap();
            pull["head"]["sha"] = json!(PENDING);
            pull["mergeable"] = json!(true);
        }
        let (status, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let retry = body["data"]["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(settled(&app, retry, task).await.result.unwrap()["outcome"], "already_published");
        crate::extensions::settle_background().await;
        assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 4);
        observe(&s, instance, "mcp:review:repaired", approval(PENDING)).await;
        crate::extensions::settle_background().await;
        accepted(&s, "check_suite", &completed_check("check_suite",61,MOVED), "ignored").await;
        assert!(repairs(&s, task).await.iter().all(|w| w["completed"] == false));
        assert_eq!(github.lock().unwrap().ready_calls, 0);
        if correction {
            assert_eq!(corrections(&s, task).await[0]["outcome"], "in_progress");
        }
        {
            let mut gh = github.lock().unwrap();
            gh.check_page = None;
            gh.actions = vec![("Required checks","completed",Some("success"))];
        }
        queue.task_published(task).await.unwrap();
        queue.task_published(task).await.unwrap();
        let work = repairs(&s, task).await;
        assert_eq!(work.len(), 2);
        assert_eq!(work[0]["completed"], true);
        assert_eq!(work[1]["source"], "issue_comment:71");
        assert_eq!(work[1]["current"], true);
        assert_eq!(work[1]["completed"], false);
        if correction {
            assert_eq!(corrections(&s, task).await[0]["candidate_commit"], PENDING);
        }
        let turns = runs(&s, rpc::kind::TASK_TURN);
        assert_eq!(turns.len(), 5);
        assert!(turns[4]["prompt"].as_str().unwrap().contains("Then log it."));
        assert_eq!(runs(&s, action::INSTANCE_CHECK).len(), 2);
        assert_eq!(github.lock().unwrap().ready_calls, 0);
    }).await;
}

#[tokio::test]
async fn conflicted_draft_preserves_fix_comment_and_queued_successor() {
    conflicted_fixup(false).await;
}

#[tokio::test]
async fn conflicted_draft_records_correction_only_at_repaired_join() {
    conflicted_fixup(true).await;
}

/// The merge commit of a repair on `main`.
const LANDED: &str = GROUP;

/// Ends a hold only once the repair's merge is proven on the default branch and in the pull request's own head: never by
/// a cancelled, unmerged or elsewhere merged repair, nor by green CI. A lost webhook is made up by the next pass, the
/// branch is updated once, and a later failure of the same test is a new one.
#[tokio::test]
async fn only_landed_repair_releases_waiters() {
    let remote = base_updates::Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        red_ci::any_round_node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        let failure = red_ci::signature("probe", "tests::port");
        red_ci::repeated(task, 61, PENDING, std::slice::from_ref(&failure)).await;
        base_updates::show(&github, remote.approved, "success");
        let set = async |query: &'static str, task: i64| {
            db::sql(query).unwrap().bind(task).statement().await.unwrap();
        };
        let state_of = async || red_ci::failure_repairs().await.pop().unwrap();
        let start = async || {
            let path = format!("/api/v1/tasks/{task}/start");
            let (status, body) = call(&s, Method::POST, &path, None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
            settled(&app, id, task).await
        };
        let held = async |why: &str| {
            reconcile::tick().await;
            assert_eq!(state_of().await.2, "open", "{why}");
            assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure", "{why}");
            let github = github.lock().unwrap();
            assert!(github.merges.is_empty() && github.updates.is_empty(), "{why}");
        };
        held("the repair is at work").await;
        let first = state_of().await.1.unwrap();
        assert_eq!(start().await.error_code.as_deref(), Some("tasks.not_ready"));

        // It is cancelled: a person is asked, and their start opens one replacement without waking this implementer.
        set("UPDATE tasks SET status = 'cancelled', ended_at = updated_at WHERE id = ?1", first).await;
        held("the repair was cancelled").await;
        let asked = red_ci::question(&s, task).await;
        assert!(asked.starts_with("Hosted CI needs a person") && asked.contains("ended without landing"), "{asked}");
        assert_eq!(start().await.status, db::Status::Succeeded);
        let owner = state_of().await.1.unwrap();
        assert_ne!(owner, first);
        assert_eq!(red_ci::failure_repairs().await.len(), 1);
        assert!(repairs(&s, task).await.is_empty() && runs(&s, rpc::kind::TASK_TURN).is_empty());
        let brief = red_ci::task_brief(&s, owner).await["brief"].clone();
        assert!(brief.as_str().unwrap().contains(&format!("Task {first} ended without landing")));
        assert_eq!(start().await.error_code.as_deref(), Some("tasks.not_ready"));
        assert_eq!(state_of().await.1, Some(owner));
        held("the replacement is at work").await;

        // It completes without a merge, then with one into another branch.
        publication(owner, 70, HEAD).await;
        github.lock().unwrap().pulls.insert(70, pull_json(70, "repair"));
        set("UPDATE tasks SET status = 'completed', ended_at = updated_at WHERE id = ?1", owner).await;
        held("the repair never merged").await;
        assert!(red_ci::question(&s, task).await.contains("its merge was not found"));
        {
            let mut github = github.lock().unwrap();
            github.contains = vec![(LANDED.to_owned(), BASE.to_owned())];
            let pull = github.pulls.get_mut(&70).unwrap();
            pull["state"] = json!("closed");
            pull["merged"] = json!(true);
            pull["merged_at"] = json!(Utc::now());
            pull["merge_commit_sha"] = json!(LANDED);
            pull["base"]["ref"] = json!("release");
        }
        held("it merged into another branch").await;
        // Into main, but main does not contain it, or GitHub does not say.
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&70).unwrap()["base"]["ref"] = json!("main");
            github.contains.clear();
        }
        held("main does not contain it").await;
        github.lock().unwrap().contains = vec![(LANDED.to_owned(), BASE.to_owned())];
        github.lock().unwrap().compare_fails = true;
        held("GitHub compares nothing").await;
        github.lock().unwrap().compare_fails = false;

        // Main contains it. The webhook was lost, so the pass finds it: the branch is updated once and only from the
        // head Orbit read, and green CI on the old head still admits nothing.
        let updated = remote.merge();
        {
            let mut github = github.lock().unwrap();
            github.updated = Some(updated);
            github.known.insert(updated, "pending");
        }
        reconcile::tick().await;
        assert_eq!(state_of().await.2, "landed");
        assert_eq!(github.lock().unwrap().updates, [(61, remote.approved.to_owned())]);
        assert!(github.lock().unwrap().merges.is_empty());
        // The new head has the approval, but GitHub does not show yet that it contains the repair.
        reconcile::tick().await;
        assert_eq!(base_updates::standing(task).await, (updated.to_owned(), updated.to_owned()));
        assert_eq!(red_ci::waiters().await.len(), 1);
        github.lock().unwrap().contains.push((LANDED.to_owned(), updated.to_owned()));
        for _ in 0..2 {
            crate::extensions::reconcile_runtime("tasks").await;
            reconcile::tick().await;
        }
        assert!(red_ci::waiters().await.is_empty());
        assert!(red_ci::question(&s, task).await.is_empty());
        // Its own CI still runs, so nothing merges before that is green.
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_not_green");
        assert!(github.lock().unwrap().merges.is_empty());
        assert_eq!(github.lock().unwrap().updates.len(), 2, "one for each head without the repair");

        // The same failure on a head without the repair only waits for the update. On one that has it, it is new.
        red_ci::repeated(task, 61, WRONG_CHECK, std::slice::from_ref(&failure)).await;
        github.lock().unwrap().updated = None;
        github.lock().unwrap().contains.pop();
        reconcile::tick().await;
        assert_eq!((red_ci::failure_repairs().await.len(), red_ci::waiters().await.len()), (1, 1));
        let asked = red_ci::question(&s, task).await;
        assert!(asked.contains("could not bring this pull request up to date"), "{asked}");
        github.lock().unwrap().contains.push((LANDED.to_owned(), updated.to_owned()));
        reconcile::tick().await;
        assert!(red_ci::waiters().await.is_empty());
        red_ci::repeated(task, 61, HEAD, std::slice::from_ref(&failure)).await;
        reconcile::tick().await;
        assert_eq!((red_ci::failure_repairs().await.len(), red_ci::waiters().await.len()), (2, 1));

        // This one comes from outside the repository. Only an approved delivery that proves it ends the wait.
        let owner = state_of().await.1.unwrap();
        let id: i64 = db::sql("SELECT max(id) FROM task_failure_repairs").unwrap().scalar().await.unwrap().unwrap();
        let objective = format!("repair-{id}");
        let review = async |run: &str, commit: &str, evidence: String| {
            db::sql(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, ?2, 'review', ?3, ?4, ?5)",
            )
            .unwrap().bind(owner).bind(run).bind(commit)
            .bind(json!({
                "objective_evidence": [{"id": objective, "evidence": evidence}], "verdict": "approved",
                "commit": commit, "blocking_findings": [], "title": "Ready", "body": "Reviewed"
            }).to_string())
            .bind(db::ts(Utc::now())).statement().await.unwrap();
        };
        let still_open = async |why: &str| {
            reconcile::tick().await;
            assert_eq!(state_of().await.2, "open", "{why}");
            assert_eq!(red_ci::waiters().await.len(), 1, "{why}");
        };
        let deliver = async |run: &str, summary: String| {
            db::sql(
                "INSERT INTO task_agents (id, task_id, scope_id, role, scope, provider, model, effort, state, created_at)
                 SELECT ?1, ?1, ?1, 'reviewer', 'per_task_group', 'codex', 'test', 'high', 'idle', ?2
                 WHERE NOT EXISTS (SELECT 1 FROM task_agents WHERE id = ?1)",
            )
            .unwrap().bind(owner).bind(db::ts(Utc::now())).statement().await.unwrap();
            db::sql(
                "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
                 VALUES (?1, ?1, ?1, ?2, 'delivery', ?3, ?4, ?5)",
            )
            .unwrap().bind(owner).bind(run).bind(WRONG_CHECK)
            .bind(json!({"verification_summary": summary}).to_string())
            .bind(db::ts(Utc::now())).statement().await.unwrap();
        };
        let confirmed = format!("ci-outside-repository-{id} confirmed: both logs show the 503");
        deliver("negated", format!("Ruled out ci-outside-repository-{id} proven: fixed the port")).await;
        review("routine", WRONG_CHECK, confirmed.clone()).await;
        still_open("a sentence that only mentions the claim is none").await;
        let claim = format!(
            "Read both logs.\nci-outside-repository-{id} proven: registry.npmjs.org answered 503, Authorization: Bearer ghs_syntheticprivatevalue0123456789"
        );
        deliver("claim", claim).await;
        still_open("the approval is older than the claim").await;
        review("silent", WRONG_CHECK, "The change names the cause".to_owned()).await;
        still_open("the review does not confirm the claim").await;
        review("elsewhere", HEAD, confirmed.clone()).await;
        still_open("the review is of another commit").await;
        let logs = Arc::new(Mutex::new(Vec::new()));
        review("confirms", WRONG_CHECK, confirmed).await;
        {
            let writer = Arc::clone(&logs);
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_ansi(false)
                .with_writer(move || Captured(Arc::clone(&writer)))
                .finish();
            let _captured = tracing::subscriber::set_default(subscriber);
            reconcile::tick().await;
        }
        assert_eq!(state_of().await.2, "outside");
        let logs = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("repair settled") && logs.contains("outside"), "{logs}");
        assert!(!logs.contains("syntheticprivatevalue") && !logs.contains("registry.npmjs.org"), "{logs}");
        assert!(red_ci::waiters().await.is_empty());
        let evidence: String = db::sql("SELECT evidence FROM task_failure_repairs WHERE id = ?1")
            .unwrap().bind(id).scalar().await.unwrap().unwrap();
        for part in ["registry.npmjs.org answered 503", "both logs show the 503", WRONG_CHECK, "[REDACTED]"] {
            assert!(evidence.contains(part), "{part}: {evidence}");
        }
        assert!(!evidence.contains("syntheticprivatevalue"), "{evidence}");

        // The same test fails again soon after. The proof was not about this failure: it is held and has its own repair,
        // however often it is read.
        red_ci::repeated(task, 61, MOVED, std::slice::from_ref(&failure)).await;
        base_updates::show(&github, updated, "success");
        for _ in 0..2 {
            reconcile::tick().await;
        }
        assert_eq!((red_ci::failure_repairs().await.len(), red_ci::waiters().await.len()), (3, 1));
        assert_eq!(state_of().await.2, "open");
        assert_eq!(admission_refusal(&s, task).await, "tasks.pr_merge.ci_repeated_failure");
        db::sql("UPDATE task_failure_repairs SET state = 'landed', merge_commit_sha = ?1 WHERE state = 'open'")
            .unwrap().bind(LANDED).statement().await.unwrap();
        // The ordinary gates are all that is left.
        base_updates::show(&github, updated, "success");
        reconcile::tick().await;
        for op in operations("tasks.pr_merge").await {
            settled(&app, op.id, task).await;
        }
        assert_eq!(github.lock().unwrap().merges, [(61, updated.to_owned())]);
    })
    .await;
}

/// What the Hub logged.
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Holds pull request 61 for a failure whose repair landed, as `refreshed` left the update of the branch: the head GitHub
/// was asked to update, and when.
async fn landed_repair(s: &TestState, task: i64, refreshed: Option<&str>) {
    red_ci::repeated(
        task,
        61,
        PENDING,
        &[red_ci::signature("conn-panel-device", "tests::port")],
    )
    .await;
    crate::extensions::settle_background().await;
    let queue = s.app.resolve::<dyn TaskMergeQueue>().await;
    queue.task_published(task).await.unwrap();
    db::sql(
        "UPDATE task_failure_repairs SET state = 'landed', merge_commit_sha = ?1, settled_at = ?2",
    )
    .unwrap()
    .bind(LANDED)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    db::sql("UPDATE task_failure_waiters SET refreshed_head = ?1, refreshed_at = ?2 WHERE ?1 IS NOT NULL")
        .unwrap()
        .bind(refreshed)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    queue.task_published(task).await.unwrap();
}

async fn start_task(app: &Application, s: &TestState, task: i64) -> db::Operation {
    let path = format!("/api/v1/tasks/{task}/start");
    let (status, body) = call(s, Method::POST, &path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["id"].as_str().unwrap().parse().unwrap();
    settled(app, id, task).await
}

/// Once the repair landed and Orbit cannot update the pull request, a start has the task take in the default branch and
/// nothing else: on a ready pull request, on a draft that waits for evidence, and on a rejected draft, whose findings go
/// along.
#[tokio::test]
async fn a_start_after_the_landing_only_takes_in_the_default_branch() {
    for case in ["ready", "waits for evidence", "rejected", "fix-up draft"] {
        let github = MockGitHub::default();
        let app = merge_app_with(
            Arc::clone(&github),
            red_ci::any_round_node_order,
            Some(TRUSTED),
        );
        app.scope(async || {
            let s = state(&app).await;
            let task = red_ci_task(&s, &github).await;
            if case == "fix-up draft" {
                github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
                red_ci::reviewed_fixup(task, "Name the port in the error").await;
            } else if case != "ready" {
                github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
                let rejection = if case == "rejected" {
                    db::sql("UPDATE task_handoffs SET receipt = ?3 WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
                        .unwrap().bind(task).bind(HEAD)
                        .bind(json!({"commit": HEAD, "verdict": "changes_requested",
                            "blocking_findings": [{"category": "regression", "description": "Fix checkout validation"}]}).to_string())
                        .statement().await.unwrap();
                    db::sql("SELECT id FROM task_handoffs WHERE task_id = ?1 AND commit_sha = ?2 AND kind = 'review'")
                        .unwrap().bind(task).bind(HEAD).scalar::<i64>().await.unwrap()
                } else {
                    None
                };
                // An earlier Hub kept the reviewer back until CI settled.
                let step = json!({"Agent": {"id": task, "candidate": HEAD, "nudged": false, "turn": {"Pending":
                    {"request_id": uuid::Uuid::now_v7(), "prompt": "Review", "event_id": null}}}});
                db::sql("UPDATE task_workflows SET state = json_set(state, '$.review.draft', json(?2), '$.step', json(?3)) WHERE task_id = ?1")
                    .unwrap().bind(task)
                    .bind(json!({"head": HEAD, "needs_evidence": case == "waits for evidence",
                        "reviewed": case == "rejected", "ci": null, "rejection": rejection}).to_string())
                    .bind(step.to_string())
                    .statement().await.unwrap();
            }
            // A failed job keeps the draft from its reviewer.
            github.lock().unwrap().failing_ci = case != "ready";
            red_ci::repeated(task, 61, PENDING, &[red_ci::signature("conn-panel-device", "tests::port")]).await;
            db::sql("INSERT INTO task_failure_repairs (project_id, signature, state, merge_commit_sha, created_at)
                     SELECT project_id, ?2, 'landed', ?3, ?4 FROM tasks WHERE id = ?1")
                .unwrap().bind(task)
                .bind(r#"{"workflow":2,"job":"lint","platform":"linux","suite":"conn-panel-device","identity":"tests::port"}"#)
                .bind(LANDED).bind(db::ts(Utc::now())).statement().await.unwrap();
            db::sql("INSERT INTO task_failure_waiters (repair_id, task_id, pull_request, refreshed_head, created_at)
                     SELECT max(id), ?1, 61, ?2, ?3 FROM task_failure_repairs")
                .unwrap().bind(task).bind(HEAD).bind(db::ts(Utc::now())).statement().await.unwrap();
            db::sql("UPDATE tasks SET attention_reason = 'check_failed', attention_since = created_at,
                         attention_message = 'Hosted CI needs a person: held' WHERE id = ?1")
                .unwrap().bind(task).statement().await.unwrap();

            assert_eq!(start_task(&app, &s, task).await.status, db::Status::Succeeded, "{case}");
            let turns = runs(&s, rpc::kind::TASK_TURN);
            assert_eq!(turns.len(), 1, "{case}");
            let prompt = turns[0]["prompt"].as_str().unwrap();
            for part in ["Only bring this task branch up to date with main", "Fetch origin/main and merge it", LANDED, "They need no repair or diagnosis here"] {
                assert!(prompt.contains(part), "{case}: {part}: {prompt}");
            }
            for part in ["Repair its cause", "Another task repairs them"] {
                assert!(!prompt.contains(part), "{case}: {part}: {prompt}");
            }
            assert_eq!(prompt.contains("Fix checkout validation"), case == "rejected", "{case}");
            assert_eq!(prompt.contains("Name the port in the error"), case == "fix-up draft", "{case}");
            if case == "fix-up draft" {
                let rounds = repairs(&s, task).await;
                assert_eq!((&rounds[0]["source"], &rounds[0]["completed"]), (&json!("review:5"), &json!(false)));
            }
            assert_eq!(red_ci::waiters().await.len(), 1, "the hold stands until a head has the repair");
        })
        .await;
    }
}

/// GitHub updated the branch, but the approval cannot follow the new head. That asks a person instead of waiting forever,
/// and their start takes over exactly that update for a new review. Nobody else's commit is taken over.
#[tokio::test]
async fn an_update_the_approval_cannot_follow_is_reviewed_again() {
    let github = MockGitHub::default();
    let app = merge_app_with(
        Arc::clone(&github),
        red_ci::any_round_node_order,
        Some(TRUSTED),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = red_ci_task(&s, &github).await;
        landed_repair(&s, task, Some(HEAD)).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
            github.moved_green = true;
            github.contains = vec![(LANDED.to_owned(), MOVED.to_owned()), (BASE.to_owned(), BASE.to_owned())];
            github.parents.insert(MOVED, vec![PENDING, BASE]);
        }
        db::sql("UPDATE task_failure_waiters SET refreshed_head = ?1, refreshed_at = ?2")
            .unwrap().bind(HEAD).bind(db::ts(Utc::now() - TimeDelta::hours(2))).statement().await.unwrap();
        for _ in 0..2 {
            reconcile::tick().await;
            let shown = red_ci::task_brief(&s, task).await;
            assert_eq!(shown["problem"]["cause"], "Unrelated check still fails", "{shown}");
            assert!(red_ci::question(&s, task).await.contains("could not bring this pull request up to date"));
        }
        // The head has the repair and is green, yet no review.
        assert!(github.lock().unwrap().enqueues.is_empty());
        assert_eq!(red_ci::waiters().await.len(), 1);

        // Its first parent is not what Orbit published.
        let refused = start_task(&app, &s, task).await;
        assert_eq!(refused.error_code.as_deref(), Some("tasks.pull_request_head_mismatch"));
        assert!(runs(&s, rpc::kind::TASK_TURN).is_empty());
        github.lock().unwrap().parents.insert(MOVED, vec![HEAD, BASE]);
        assert_eq!(start_task(&app, &s, task).await.status, db::Status::Succeeded);
        let turns = runs(&s, rpc::kind::TASK_TURN);
        let prompt = turns.last().unwrap()["prompt"].as_str().unwrap();
        assert!(prompt.contains(&format!("fast-forward the task branch to exactly {MOVED}")), "{prompt}");
        let published: String = db::sql("SELECT json_extract(pull_request, '$.commit') FROM task_publications WHERE task_id = ?1")
            .unwrap().bind(task).scalar().await.unwrap().unwrap();
        assert_eq!(published, MOVED);
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        assert_eq!(patch_project(&s, json!({"auto_merge": "on"})).await.0, StatusCode::OK);
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.review_required"));
    })
    .await;
}

/// Runs the task's round on GitHub's update of its branch: the check, the review and the turns.
fn updated_head_order(kind: &str, params: &Value) -> Result<Value, ActionError> {
    match kind {
        rpc::kind::TASK_TURN => {
            let review = params["prompt"]
                .as_str()
                .unwrap()
                .starts_with("Independently review");
            let thread = if review {
                "mcp:review:reviewer"
            } else {
                "implementer"
            };
            Ok(json!({"thread_id": thread, "run_id": params["request_id"]}))
        }
        _ => feedback_node_order(kind, params),
    }
}

/// The task delivers exactly the head GitHub made of its branch. Nothing is left to push: the delivery is checked, becomes a
/// draft, has a review of its own and is admitted on its own green CI, also when a restart cuts its publication off.
#[tokio::test]
async fn a_delivered_update_is_checked_reviewed_and_admitted() {
    for case in ["ready", "cut off", "fix-up draft"] {
        let cut_off = case == "cut off";
        let github = MockGitHub::default();
        let app = merge_app_with(Arc::clone(&github), updated_head_order, Some(TRUSTED));
        app.scope(async || {
            let s = state(&app).await;
            let (task, instance) = feedback_task(&s, &github).await;
            // The other pull requests of the fixture stay out of the queue.
            for number in [62, 63] {
                github.lock().unwrap().pulls.get_mut(&number).unwrap()["draft"] = json!(true);
            }
            landed_repair(&s, task, Some(HEAD)).await;
            {
                let mut github = github.lock().unwrap();
                let pull = github.pulls.get_mut(&61).unwrap();
                pull["head"]["sha"] = json!(MOVED);
                pull["mergeable"] = json!(true);
                github.contains = vec![(LANDED.to_owned(), MOVED.to_owned()), (BASE.to_owned(), BASE.to_owned())];
                github.parents.insert(MOVED, vec![HEAD, BASE]);
            }
            db::sql("UPDATE task_failure_waiters SET refreshed_head = ?1, refreshed_at = ?2")
                .unwrap().bind(HEAD).bind(db::ts(Utc::now() - TimeDelta::hours(2))).statement().await.unwrap();
            if case == "fix-up draft" {
                github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
                red_ci::reviewed_fixup(task, "Name the port in the error").await;
            } else {
            // A pull request that Orbit marked ready keeps the draft it came from.
            db::sql("UPDATE task_workflows SET state = json_set(state, '$.review.draft', json(?2)) WHERE task_id = ?1")
                .unwrap().bind(task)
                .bind(json!({"head": HEAD, "needs_evidence": false, "reviewed": true, "ci": "Green", "ready": true}).to_string())
                .statement().await.unwrap();
            }
            reconcile::tick().await;
            let started = start_task(&app, &s, task).await;
            assert_eq!(started.status, db::Status::Succeeded, "{:?} {:?}", started.error_code, started.error);
            assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 1);
            assert_eq!(github.lock().unwrap().pulls[&61]["draft"], true);

            s.bus.agent().unwrap().hold_kind(action::INSTANCE_SLEEP_FROZEN);
            github.lock().unwrap().pull_fails = cut_off;
            observe(&s, instance, "implementer", json!({
                "candidate_commit": MOVED, "check_results": [], "verification_summary": "Took in the default branch",
                "objective_evidence": [{"id": "tests", "evidence": "Checked changes"}]
            })).await;
            let check = operations("tasks.check").await[0].id;
            assert_eq!(settled(&app, check, task).await.status, db::Status::Succeeded);
            crate::extensions::settle_background().await;
            if cut_off {
                assert_eq!(runs(&s, rpc::kind::TASK_TURN).len(), 1, "no review before its publication");
                flagged_publication(&app, &s, task).await;
                park_refused(&app, task, instance).await;
                github.lock().unwrap().pull_fails = false;
                db::sql("UPDATE tasks SET attention_reason = NULL, attention_message = NULL, attention_since = NULL WHERE id = ?1")
                    .unwrap().bind(task).statement().await.unwrap();
                crate::extensions::reconcile_runtime("tasks").await;
                crate::extensions::settle_background().await;
            }
            // The publication and its review go out in the background.
            for _ in 0..400 {
                if runs(&s, rpc::kind::TASK_TURN).len() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            crate::api::tests::task_settled(&app, task).await;
            let turns = runs(&s, rpc::kind::TASK_TURN);
            let shown = red_ci::task_brief(&s, task).await;
            assert_eq!(turns.len(), 2, "{case}: {} {}", shown["status"], shown["attention"]);
            assert!(turns[1]["prompt"].as_str().unwrap().contains(MOVED));
            assert!(runs(&s, action::INSTANCE_TASK_EXPORT).is_empty(), "GitHub has the commit");
            reconcile::tick().await;
            assert!(github.lock().unwrap().enqueues.is_empty(), "not before its review");

            observe(&s, instance, "mcp:review:reviewer", json!({"commit": MOVED, "verdict": "approved", "blocking_findings": [],
                "objective_evidence": [{"id": "tests", "evidence": "Verified changes"}], "title": "Ready", "body": "Reviewed"})).await;
            crate::extensions::settle_background().await;
            reconcile::tick().await;
            assert!(github.lock().unwrap().enqueues.is_empty(), "not before its own green CI");
            github.lock().unwrap().moved_green = true;
            for _ in 0..3 {
                reconcile::tick().await;
                for op in operations("tasks.pr_merge").await {
                    settled(&app, op.id, task).await;
                }
            }
            assert!(red_ci::waiters().await.is_empty());
            assert!(repairs(&s, task).await.iter().all(|round| round["completed"] == true), "{case}");
            assert_eq!(github.lock().unwrap().enqueues, [61], "{case}");
        })
        .await;
    }
}

/// A clean merge whose context lines changed is one the approval does not follow. The compared head asks at once.
#[tokio::test]
async fn a_refused_carry_after_an_update_asks_at_once() {
    let remote = base_updates::Remote::new();
    let github = MockGitHub::default();
    let app = merge_app_on(
        Arc::clone(&github),
        red_ci::any_round_node_order,
        None,
        Some(remote.path().to_owned()),
    );
    app.scope(async || {
        let s = state(&app).await;
        let task = base_updates::approved(&s, &github, &remote).await;
        base_updates::show(&github, remote.approved, "success");
        // Main changes a line next to the task's own, which merges cleanly.
        remote.git(&["checkout", "-q", "main"]);
        let text = std::fs::read_to_string(remote.path().join("code")).unwrap();
        remote.commit("code", &text.replace("line 27\n", "line 27, reworded\n"));
        remote.git(&["checkout", "-q", BRANCH]);
        let updated = remote.merge();
        {
            let mut github = github.lock().unwrap();
            github.updated = Some(updated);
            github.known.insert(updated, "success");
        }
        landed_repair(&s, task, None).await;
        assert_eq!(
            github.lock().unwrap().updates,
            [(61, remote.approved.to_owned())]
        );
        reconcile::tick().await;
        assert_eq!(base_updates::standing(task).await.0, remote.approved);
        assert!(
            base_updates::carries(task).await[0]
                .1
                .contains("patch changed")
        );
        for _ in 0..2 {
            reconcile::tick().await;
            assert!(
                red_ci::question(&s, task)
                    .await
                    .starts_with("Hosted CI needs a person")
            );
        }
        let shown = red_ci::task_brief(&s, task).await;
        assert_eq!(
            shown["problem"]["cause"], "Unrelated check still fails",
            "{shown}"
        );
        assert!(github.lock().unwrap().merges.is_empty());
        assert_eq!(github.lock().unwrap().updates.len(), 1);
    })
    .await;
}

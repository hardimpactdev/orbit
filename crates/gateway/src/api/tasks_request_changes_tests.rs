//! `task:request-changes` on disposable fixtures over the Gateway's HTTP API and MCP, with a fake node whose Conn
//! deduplicates turns by their client request ID, can refuse a turn or lose its reply, and checks every candidate:
//! - two correction rounds on a standalone task, each with a fresh independent reviewer and a new held approval, on the
//!   same task, copy and branch, with the exact feedback once, a changed checked commit and no publication;
//! - a project switch to `pr_when_done`, a rejected review with rework, and a restart while waiting for re-review;
//! - replay after a lost response, later rounds and restart; reuse with other inputs; stale and old approvals;
//! - a completed group corrected as one parent round without reopening its slices;
//! - a published approval offered on a sleeping copy, with stale approvals, busy or ended tasks and a pull request GitHub
//!   cannot confirm refused;
//! - refusals with no side effects: unauthorized, invalid, subtask, interactive, published, released, copy gone;
//! - an interactive task refused while still edited and corrected as an automated task after `task:finish`;
//! - a concurrent Complete, a refused and a lost correction dispatch, and a failed release.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::testing::MakesHttpRequests as _;
use orbit_proto::{
    ActionError, action,
    conn::{Event, Observation, ReceiptFile},
    rpc,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::runner::{count, node};
use super::{
    READY, T, code, command, create_unqueued, last_check, lifecycle_done, ready, settle_check,
    show, tool,
};
use crate::api::tests::{TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db;

const NODE: &str = "correction-node";
const C1: &str = "c111111111111111111111111111111111111111";
const C2: &str = "c222222222222222222222222222222222222222";
const C3: &str = "c333333333333333333333333333333333333333";
const C4: &str = "c444444444444444444444444444444444444444";
const C5: &str = "c555555555555555555555555555555555555555";
const F1: &str =
    "Return 404, not 500, when the Project is missing.\n  Keep the message: \"no such project\".";
const F2: &str = "Also log the missing Project ID at debug level.";

/// Conn on the task's copy: one thread per agent conversation, one run per client request ID.
#[derive(Default)]
struct FakeConn {
    turns: Mutex<HashMap<String, (String, String)>>,
    /// Each turn Conn accepted, once per client request ID.
    deliveries: Mutex<Vec<Value>>,
    threads: AtomicUsize,
    events: AtomicUsize,
    /// Upcoming turns to refuse before Conn records them.
    refuse: AtomicUsize,
    /// Upcoming replies to lose after Conn recorded the turn.
    lose: AtomicUsize,
}

fn take(counter: &AtomicUsize) -> bool {
    counter
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
}

impl FakeConn {
    fn turn(&self, params: &Value) -> Result<Value, ActionError> {
        if take(&self.refuse) {
            return Err(ActionError::coded(
                "conn.unavailable",
                "Conn refused the turn.",
            ));
        }
        let request = params["request_id"].as_str().unwrap().to_owned();
        let (thread, run) = {
            let mut turns = self.turns.lock().unwrap();
            if let Some(known) = turns.get(&request) {
                known.clone()
            } else {
                let thread = params["target"]["thread_id"].as_str().map_or_else(
                    || {
                        let role = if params["target"]["title"]
                            .as_str()
                            .unwrap()
                            .starts_with("Reviewer agent")
                        {
                            "reviewer"
                        } else {
                            "implementer"
                        };
                        let n = self.threads.fetch_add(1, Ordering::SeqCst) + 1;
                        format!("{role}-{n}")
                    },
                    str::to_owned,
                );
                let run = format!("run-{request}");
                turns.insert(request, (thread.clone(), run.clone()));
                self.deliveries.lock().unwrap().push(params.clone());
                (thread, run)
            }
        };
        if take(&self.lose) {
            return Err(ActionError::coded("conn.timeout", "The reply was lost."));
        }
        Ok(json!({"thread_id": thread, "run_id": run}))
    }

    fn deliveries(&self) -> Vec<Value> {
        self.deliveries.lock().unwrap().clone()
    }

    /// The Conn thread that took `turn`.
    fn thread(&self, turn: &Value) -> String {
        self.turns.lock().unwrap()[turn["request_id"].as_str().unwrap()]
            .0
            .clone()
    }

    fn last(&self) -> Value {
        self.deliveries().pop().unwrap()
    }

    /// How many accepted implementer turns carried `text`. Reviewers receive the feedback with every review.
    fn carrying(&self, text: &str) -> usize {
        let turns = self.turns.lock().unwrap().clone();
        self.deliveries()
            .iter()
            .filter(|turn| {
                turns[turn["request_id"].as_str().unwrap()]
                    .0
                    .starts_with("implementer")
                    && turn["prompt"].as_str().unwrap().contains(text)
            })
            .count()
    }

    /// Ends the accepted turn `turn` with `receipt`, as Conn reports it.
    async fn finish(&self, instance: u64, turn: &Value, receipt: Value) {
        let handoff = turn["request_id"].as_str().unwrap();
        let (thread, run) = self.turns.lock().unwrap()[handoff].clone();
        let n = self.events.fetch_add(1, Ordering::SeqCst);
        let observation = Observation {
            instance_id: instance,
            event_id: format!("event-{n}"),
            thread_id: thread,
            project_id: "project".into(),
            delegated: false,
            occurred_at: Utc::now(),
            initial: false,
            event: Event::TurnFinished {
                run_id: run.clone(),
            },
        };
        crate::api::tests::finish_handoff(
            NODE,
            &observation,
            &run,
            handoff,
            ReceiptFile::Present(receipt.to_string()),
        )
        .await;
    }
}

fn app(conn: Arc<FakeConn>) -> Application {
    crate::app::testing_mcp_with(move |state| {
        let conn = Arc::clone(&conn);
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_TURN => conn.turn(params),
            rpc::kind::TASK_METRICS => {
                let thread = params["thread_id"].as_str().unwrap();
                Ok(json!({
                    "usage": {"Ok": super::usage_sample(thread, 1, None)},
                    "line_diff": {"Ok": {"threadId": thread, "turns": 1, "files": 1, "additions": 1, "deletions": 0}},
                }))
            }
            action::INSTANCE_CHECK => Ok(json!({"exit_code": 0, "output": "checks green"})),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

fn delivery(commit: &str) -> Value {
    json!({
        "candidate_commit": commit,
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "verification_summary": "Targeted checks passed.",
    })
}

fn approval(commit: &str) -> Value {
    json!({
        "verdict": "approved", "commit": commit, "blocking_findings": [],
        "title": "Fix the missing Project answer", "body": "Reviewed.",
    })
}

fn rejection(commit: &str) -> Value {
    json!({
        "verdict": "changes_requested", "commit": commit,
        "blocking_findings": [{"category": "regression", "description": "The 404 body lost its message."}],
    })
}

/// The task's own active restricted copy on [`NODE`], branch named after it, as provisioning leaves it.
async fn copy(project: i64, task: i64) -> u64 {
    let name = format!("task-{task}-fixture");
    let now = Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: NODE.into(),
            worker_node: None,
            name: name.clone(),
            branch: Some(name.clone()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    db::instances::set_status(instance.id, "active", now)
        .await
        .unwrap();
    db::instances::restrict_guest(instance.id).await.unwrap();
    db::conn::reserve(instance.id, NODE, "10.44.0.20", (3800, 3899), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    db::sql(
        "INSERT INTO task_instances (task_id, name, instance_id, host) VALUES (?1, ?2, ?3, ?4)",
    )
    .unwrap()
    .bind(task)
    .bind(&name)
    .bind(instance.id)
    .bind(NODE)
    .statement()
    .await
    .unwrap();
    u64::try_from(instance.id).unwrap()
}

/// A test Gateway with Tasks, one Project and its node.
async fn gateway(app: &Application) -> (TestState, i64) {
    let (s, project) = ready(app).await;
    node(&s, NODE, "linux", true).await;
    (s, project)
}

/// Starts `task` on its copy and returns the copy's ID.
async fn started(app: &Application, s: &TestState, project: i64, task: &Value) -> u64 {
    let instance = copy(project, task.as_i64().unwrap()).await;
    let (status, body) = call(s, Method::POST, &format!("{T}/{task}/start"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        lifecycle_done(app, &body["data"], "tasks.provision")
            .await
            .status,
        orbit_extension::OperationStatus::Succeeded
    );
    instance
}

/// Ends the current implementer turn with a delivery of `commit` and settles its check.
async fn deliver(app: &Application, conn: &FakeConn, instance: u64, commit: &str) -> db::Operation {
    conn.finish(instance, &conn.last(), delivery(commit)).await;
    settle_check(app, last_check().await).await
}

/// Delivers `commit`, then the reviewer approves it.
async fn deliver_and_approve(app: &Application, conn: &FakeConn, instance: u64, commit: &str) {
    let check = deliver(app, conn, instance, commit).await;
    assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
    let review = conn.last();
    assert!(conn.thread(&review).starts_with("reviewer"), "{review}");
    conn.finish(instance, &review, approval(commit)).await;
}

async fn request(
    s: &TestState,
    task: &Value,
    approval: &Value,
    feedback: &str,
    id: Uuid,
) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("{T}/{task}/request-changes"),
        Some(json!({"review_approval_id": approval, "feedback": feedback, "request_id": id})),
    )
    .await
}

fn actions(task: &Value) -> Vec<String> {
    task["hub"]["available_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_owned())
        .collect()
}

/// The held approval `task:show` offers, after checking that it is offered with complete and cancel.
async fn offered(s: &TestState, task: &Value) -> Value {
    let shown = show(s, task).await;
    assert_eq!(shown["status"], "waiting_for_review", "{shown}");
    assert_eq!(
        actions(&shown),
        ["complete", "cancel", "request_changes"],
        "{shown}"
    );
    let approval = shown["hub"]["review_approval_id"].clone();
    assert!(
        approval.as_str().is_some_and(|id| !id.is_empty()),
        "{shown}"
    );
    approval
}

/// Nothing ever left the copy: no export, push or pull request order and no publication Operation or record.
async fn unpublished(s: &TestState, task: &Value) {
    let agent = s.bus.agent().unwrap();
    assert!(
        agent.runs().iter().all(|run| !matches!(
            run.kind.as_str(),
            action::INSTANCE_TASK_EXPORT | action::INSTANCE_TASK_VERIFY
        )),
        "no task branch left the copy"
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE kind IN ('tasks.sync', 'tasks.publish', 'tasks.pr_ready')").await,
        0
    );
    let shown = show(s, task).await;
    assert_eq!(shown["pull_request"], Value::Null, "{shown}");
    assert_eq!(
        db::sql("SELECT release_started_at IS NULL AND merged_at IS NULL FROM tasks WHERE id = ?1")
            .unwrap()
            .bind(task.as_i64().unwrap())
            .scalar::<bool>()
            .await
            .unwrap(),
        Some(true)
    );
}

async fn instance_id(s: &TestState, task: &Value) -> Value {
    show(s, task).await["instance_id"].clone()
}

async fn branch(task: &Value) -> String {
    db::sql("SELECT name FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_correction_rounds_hold_each_new_candidate_with_a_fresh_independent_reviewer() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = gateway(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "deliverables": command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        let a1 = offered(&s, &task).await;
        let copy_before = instance_id(&s, &task).await;
        let branch_before = branch(&task).await;
        let first_reviewer = conn.deliveries()[1]["request_id"].clone();
        let (first_thread, _) = conn.turns.lock().unwrap()[first_reviewer.as_str().unwrap()].clone();
        assert_eq!(show(&s, &task).await["corrections"], json!([]));

        // A stale identifier and an invalid body change nothing.
        let (status, body) = request(&s, &task, &json!("not-the-approval"), F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.approval_stale"), "{body}");
        let (status, body) = request(&s, &task, &a1, " \t\n", Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"), "{body}");
        assert_eq!(offered(&s, &task).await, a1);
        assert_eq!(count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.request_changes'").await, 0);

        // Round 1 over MCP: admitted, approval revoked at once, the exact feedback delivered once to the implementer.
        let r1 = Uuid::new_v4();
        let turns_before = conn.deliveries().len();
        let (accepted, error) = tool(&s, "task-request-changes", json!({
            "task": task, "review_approval_id": a1, "feedback": F1, "request_id": r1,
        })).await;
        assert!(!error, "{accepted}");
        let op1 = lifecycle_done(&app, &accepted["operation"], "tasks.request_changes").await;
        assert_eq!(op1.status, orbit_extension::OperationStatus::Succeeded);
        let stored = db::get_operation(op1.id).await.unwrap().unwrap();
        let result = stored.result.clone().unwrap();
        assert_eq!(result["task_id"], task);
        assert_eq!(result["request_id"], json!(r1));
        assert_eq!(result["round"], 1);
        assert_eq!(result["review_approval_id"], a1);
        assert_eq!(result["prior_candidate_commit"], C1);
        assert_eq!(result["replayed"], false);
        assert_eq!(result.as_object().unwrap().len(), 7, "no receipt in the result: {result}");
        let running = show(&s, &task).await;
        assert_eq!(running["status"], "running");
        assert_eq!(actions(&running), ["start", "cancel"]);
        assert_eq!(running["hub"]["review_approval_id"], Value::Null);
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.not_completable"), "{body}");
        assert_eq!(conn.deliveries().len(), turns_before + 1);
        let correction = conn.last();
        let prompt = correction["prompt"].as_str().unwrap();
        assert!(prompt.contains(F1) && prompt.contains(C1), "{prompt}");
        assert_eq!(correction["target"]["type"], "existing");
        assert_eq!(conn.carrying(F1), 1);

        // Replays: the original Operation after the lost response; other inputs conflict.
        let (status, replay) = request(&s, &task, &a1, F1, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
        assert_eq!(replay["data"]["id"], json!(op1.id));
        let (status, body) = request(&s, &task, &a1, "Something else.", r1).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.idempotency_conflict"), "{body}");
        let (status, body) = request(&s, &task, &json!("other"), F1, r1).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.idempotency_conflict"), "{body}");
        assert_eq!(conn.carrying(F1), 1, "replays never send the feedback again");

        // The Project switches to pr_when_done mid-correction; the round stays held.
        let (status, body) = call(&s, Method::PATCH, "/api/v1/projects/shop", Some(json!({"task_pr_mode": "pr_when_done"}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // An unchanged commit fails the check without running it and goes back to the implementer.
        let checks_before = s.bus.agent().unwrap().runs().iter().filter(|r| r.kind == action::INSTANCE_CHECK).count();
        let unchanged = deliver(&app, &conn, instance, C1).await;
        assert_eq!(unchanged.status, db::Status::Failed);
        assert_eq!(unchanged.error_code.as_deref(), Some("tasks.check_failed"));
        assert_eq!(s.bus.agent().unwrap().runs().iter().filter(|r| r.kind == action::INSTANCE_CHECK).count(), checks_before);
        assert!(conn.last()["prompt"].as_str().unwrap().contains("prior approved candidate"));

        // A changed commit passes; a fresh reviewer (new conversation) reviews the whole candidate with the feedback.
        assert_eq!(deliver(&app, &conn, instance, C2).await.status, db::Status::Succeeded);
        let review = conn.last();
        assert_eq!(review["target"]["type"], "new", "{review}");
        let prompt = review["prompt"].as_str().unwrap();
        assert!(prompt.contains(F1) && prompt.contains(C1) && prompt.contains(C2), "{prompt}");
        // The reviewer rejects; the implementer reworks in the same round and the same reviewer re-reviews.
        conn.finish(instance, &review, rejection(C2)).await;
        assert_eq!(show(&s, &task).await["status"], "running");
        assert!(conn.last()["prompt"].as_str().unwrap().contains("The 404 body lost its message."));
        assert_eq!(deliver(&app, &conn, instance, C3).await.status, db::Status::Succeeded);
        let rereview = conn.last();
        assert_eq!(rereview["target"]["type"], "existing");
        let (correction_thread, _) = conn.turns.lock().unwrap()[rereview["request_id"].as_str().unwrap()].clone();
        assert_ne!(correction_thread, first_thread, "never the reviewer that approved the prior candidate");
        assert_eq!(show(&s, &task).await["status"], "reviewing");

        // A restart while waiting for re-review: recovery releases nothing.
        let state = app.resolve::<crate::AppState>().await;
        crate::operations::resume(&state).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        let waiting = show(&s, &task).await;
        assert_eq!(waiting["status"], "reviewing");
        assert_eq!(actions(&waiting), ["start", "cancel"]);
        unpublished(&s, &task).await;

        conn.finish(instance, &rereview, approval(C3)).await;
        crate::extensions::reconcile_runtime("tasks").await;
        let a2 = offered(&s, &task).await;
        assert_ne!(a2, a1);
        unpublished(&s, &task).await;
        let held = show(&s, &task).await;
        assert_eq!(held["instance_id"], copy_before);
        assert_eq!(branch(&task).await, branch_before);
        assert_eq!(held["corrections"][0]["round"], 1);
        assert_eq!(held["corrections"][0]["feedback"], F1);
        assert_eq!(held["corrections"][0]["review_approval_id"], a1);
        assert_eq!(held["corrections"][0]["prior_candidate_commit"], C1);
        assert_eq!(held["corrections"][0]["candidate_commit"], C3);
        assert_eq!(held["corrections"][0]["outcome"], "approved");
        assert_eq!(held["corrections"][0]["prior_reviewer"]["conn"]["thread_id"], json!(first_thread));
        assert!(!held.to_string().contains(a2.as_str().unwrap()) || held["hub"]["review_approval_id"] == a2);

        // The old approval never admits round 2; the new one does, and round 1 still replays.
        let (status, body) = request(&s, &task, &a1, F2, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.approval_stale"), "{body}");
        let r2 = Uuid::new_v4();
        let (status, body) = request(&s, &task, &a2, F2, r2).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op2 = lifecycle_done(&app, &body["data"], "tasks.request_changes").await;
        super::task_settled(&app, &task).await;
        assert_eq!(db::get_operation(op2.id).await.unwrap().unwrap().result.unwrap()["round"], 2);
        let (status, replay) = request(&s, &task, &a1, F1, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
        assert_eq!(replay["data"]["id"], json!(op1.id));
        assert_eq!(conn.carrying(F2), 1);
        assert!(conn.last()["prompt"].as_str().unwrap().contains(C3));

        deliver(&app, &conn, instance, C4).await;
        let review = conn.last();
        assert_eq!(review["target"]["type"], "new", "round 2 has its own fresh reviewer");
        conn.finish(instance, &review, approval(C4)).await;
        let a3 = offered(&s, &task).await;
        assert!(a3 != a1 && a3 != a2);
        let history = show(&s, &task).await["corrections"].clone();
        assert_eq!(history.as_array().unwrap().len(), 2);
        assert_eq!(history[1]["candidate_commit"], C4);
        assert_eq!(history[1]["prior_candidate_commit"], C3);
        assert_eq!(history[1]["review_approval_id"], a2);
        assert_eq!(conn.carrying(F1), 1);
        unpublished(&s, &task).await;
        assert_eq!(instance_id(&s, &task).await, copy_before);

        // Cancel still ends the task; history stays readable and replays still answer.
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/cancel"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.cancel").await;
        super::task_settled(&app, &task).await;
        let ended = show(&s, &task).await;
        assert_eq!(ended["status"], "cancelled");
        assert_eq!(ended["corrections"].as_array().unwrap().len(), 2);
        let (status, replay) = request(&s, &task, &a2, F2, r2).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
        assert_eq!(replay["data"]["id"], json!(op2.id));
        let (status, body) = request(&s, &task, &a3, F2, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.not_correctable"), "{body}");
        let _ = C5;
    })
    .await;
}

async fn set(sql: &'static str, task: &Value) {
    db::sql(sql)
        .unwrap()
        .bind(task.as_i64().unwrap())
        .statement()
        .await
        .unwrap();
}

/// A refused request leaves the held approval exactly as it was, and the read no longer offers it while ineligible.
async fn refused(s: &TestState, task: &Value, approval: &Value, expected: &str) {
    let shown = show(s, task).await;
    assert!(
        !actions(&shown).contains(&"request_changes".to_owned()),
        "{shown}"
    );
    assert_eq!(shown["hub"]["review_approval_id"], Value::Null, "{shown}");
    let (status, body) = request(s, task, approval, F1, Uuid::new_v4()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, expected),
        "{body}"
    );
    let after = show(s, task).await;
    assert_eq!(after["status"], "waiting_for_review");
    assert_eq!(after["corrections"], json!([]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_completed_group_is_corrected_as_one_parent_round_and_ineligible_requests_change_nothing()
{
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = gateway(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Split", "brief": READY, "status": "todo", "subtasks": [
                {"title": "First", "brief": "**Slice:** the table", "deliverables": command()},
                {"title": "Second", "brief": "**Slice:** the page", "deliverables": command()},
            ],
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        deliver_and_approve(&app, &conn, instance, C2).await;
        let held_approval = offered(&s, &task).await;
        let slices = show(&s, &task).await["subtasks"].clone();
        assert!(slices.as_array().unwrap().iter().all(|slice| slice["status"] == "completed"), "{slices}");
        let ops = count("SELECT COUNT(*) FROM operations").await;

        // Refusals with no side effects.
        let subtask = &slices[0]["id"];
        let (status, body) = request(&s, subtask, &held_approval, F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.subtask_lifecycle"), "{body}");
        let (status, body) = request(&s, &json!(999_999), &held_approval, F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"), "{body}");
        db::insert_node("outsider", "10.44.0.81", &[], Utc::now()).await.unwrap();
        db::access::set_address("outsider", Some("10.44.0.81")).await.unwrap();
        for (method, suffix) in [(Method::GET, ""), (Method::POST, "/request-changes")] {
            let response = s
                .app
                .request(method, format!("{T}/{task}{suffix}"))
                .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 81))
                .await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        // A pull request whose head is not the held approval.
        set("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, '{\"number\": 7, \"url\": \"https://github.com/acme/shop/pull/7\", \"commit\": \"c111111111111111111111111111111111111111\"}')", &task).await;
        refused(&s, &task, &held_approval, "tasks.publication_started").await;
        set("DELETE FROM task_publications WHERE task_id = ?1", &task).await;
        // A release that started but never recorded a pull request, failed or not, still counts.
        set("UPDATE tasks SET release_started_at = '2026-12-15 00:00:00+00:00' WHERE id = ?1", &task).await;
        refused(&s, &task, &held_approval, "tasks.publication_started").await;
        set("UPDATE tasks SET release_started_at = NULL WHERE id = ?1", &task).await;
        set("UPDATE tasks SET attention_reason = 'publish_failed', attention_since = '2026-12-15 00:00:00+00:00' WHERE id = ?1", &task).await;
        refused(&s, &task, &held_approval, "tasks.publication_started").await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1", &task).await;
        set("UPDATE instances SET status = 'failed' WHERE id = (SELECT instance_id FROM task_instances WHERE task_id = ?1)", &task).await;
        refused(&s, &task, &held_approval, "tasks.instance_unavailable").await;
        set("UPDATE instances SET status = 'active' WHERE id = (SELECT instance_id FROM task_instances WHERE task_id = ?1)", &task).await;
        set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1", &task).await;
        refused(&s, &task, &held_approval, "tasks.not_correctable").await;
        set("UPDATE tasks SET mode = NULL WHERE id = ?1", &task).await;
        assert_eq!(offered(&s, &task).await, held_approval);
        assert_eq!(count("SELECT COUNT(*) FROM operations").await, ops, "refusals start nothing");

        // One parent correction over the combined candidate; completed slices stay completed and never rerun.
        let (status, body) = request(&s, &task, &held_approval, F1, Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.request_changes").await;
        let turn = conn.last();
        let prompt = turn["prompt"].as_str().unwrap();
        assert!(prompt.contains("combined candidate") && prompt.contains(F1) && prompt.contains(C2), "{prompt}");
        assert!(!prompt.contains("Subtask:"), "{prompt}");
        assert_eq!(show(&s, &task).await["subtasks"], slices);
        deliver(&app, &conn, instance, C3).await;
        let review = conn.last();
        assert_eq!(review["target"]["type"], "new");
        assert!(review["prompt"].as_str().unwrap().contains("whole combined candidate"));
        conn.finish(instance, &review, approval(C3)).await;
        let next = offered(&s, &task).await;
        assert_ne!(next, held_approval);
        let held = show(&s, &task).await;
        assert_eq!(held["subtasks"], slices, "slices unchanged, none added or reopened");
        assert_eq!(held["corrections"][0]["candidate_commit"], C3);
        assert_eq!(count("SELECT COUNT(*) FROM task_handoffs WHERE work_id != task_id").await, 4);
        unpublished(&s, &task).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_and_lost_dispatches_recover_and_a_concurrent_complete_never_releases_a_correction()
{
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = gateway(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "deliverables": command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        let a1 = offered(&s, &task).await;

        // Conn refuses the correction turn: the request stays admitted and the approval stays revoked.
        conn.refuse.store(1, Ordering::SeqCst);
        let r1 = Uuid::new_v4();
        let (status, body) = request(&s, &task, &a1, F1, r1).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.request_changes").await;
        super::task_settled(&app, &task).await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
        let flagged = show(&s, &task).await;
        assert_eq!(flagged["status"], "running");
        assert_eq!(flagged["attention"]["reason"], "turn_failed");
        assert_eq!(flagged["corrections"][0]["outcome"], "in_progress");
        assert_eq!(conn.carrying(F1), 0);
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/complete"), None).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.not_completable"), "{body}");
        // A restart does not resend a refused turn on its own; task:start does, with the same feedback. The restart's
        // background parks end first, so the start never meets one (a park takes the task lock only to check and to
        // record its sleep).
        crate::extensions::reconcile_runtime("tasks").await;
        crate::extensions::settle_background().await;
        assert_eq!(conn.carrying(F1), 0);
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.provision").await;
        assert_eq!(conn.carrying(F1), 1);
        assert_eq!(show(&s, &task).await["needs_attention"], false);

        // The reviewer turn's reply is lost after Conn accepted it; after a restart task:start reconciles it once.
        conn.lose.store(1, Ordering::SeqCst);
        deliver(&app, &conn, instance, C2).await;
        let reviews = conn.deliveries().len();
        assert_eq!(show(&s, &task).await["attention"]["reason"], "turn_failed");
        let state = app.resolve::<crate::AppState>().await;
        crate::operations::resume(&state).await.unwrap();
        crate::extensions::reconcile_runtime("tasks").await;
        crate::extensions::settle_background().await;
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(&app, &body["data"], "tasks.provision").await;
        assert_eq!(conn.deliveries().len(), reviews, "the same reviewer turn, deduplicated by Conn");
        assert_eq!(show(&s, &task).await["status"], "reviewing");
        unpublished(&s, &task).await;
        conn.finish(instance, &conn.last(), approval(C2)).await;
        let a2 = offered(&s, &task).await;

        // A correction and a Complete race: only the first acts. Complete cannot release a revoked approval.
        let r2 = Uuid::new_v4();
        let complete = format!("{T}/{task}/complete");
        let ((req_status, req_body), (done_status, done_body)) = tokio::join!(
            request(&s, &task, &a2, F2, r2),
            call(&s, Method::POST, &complete, None),
        );
        assert!(
            !(req_status == StatusCode::ACCEPTED && done_status == StatusCode::ACCEPTED),
            "{req_body} {done_body}"
        );
        if req_status == StatusCode::ACCEPTED {
            assert_eq!(code(&done_body), "extension.busy", "{done_body}");
            lifecycle_done(&app, &req_body["data"], "tasks.request_changes").await;
            super::task_settled(&app, &task).await;
            let (status, body) = call(&s, Method::POST, &complete, None).await;
            assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.not_completable"), "{body}");
            unpublished(&s, &task).await;
        } else {
            assert_eq!(done_status, StatusCode::ACCEPTED, "{done_body}");
            assert_eq!(code(&req_body), "extension.busy", "{req_body}");
            let (status, body) = request(&s, &task, &a2, F2, r2).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(show(&s, &task).await["corrections"].as_array().unwrap().len(), 1);
        }
    })
    .await;
}

/// The interactive state `task`'s workflow holds, as `task:turn` and `task:finish` leave it.
async fn interactive_state(task: &Value, state: &Value) {
    db::sql("UPDATE task_workflows SET state = json_set(state, '$.interactive', json(?2)) WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_interactive_task_takes_changes_as_an_automated_task_and_an_edited_one_refuses()
{
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = gateway(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "deliverables": command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        let a1 = offered(&s, &task).await;
        let ops = count("SELECT COUNT(*) FROM operations").await;

        // Still edited before `task:finish`, with or without interactive state yet: not offered and refused.
        set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1", &task).await;
        refused(&s, &task, &a1, "tasks.not_correctable").await;
        interactive_state(&task, &json!({"turns": 1})).await;
        refused(&s, &task, &a1, "tasks.not_correctable").await;
        assert_eq!(count("SELECT COUNT(*) FROM operations").await, ops, "refusals start nothing");

        // After `task:finish` the approval is offered and corrected exactly as on an automated task.
        interactive_state(&task, &json!({"turns": 1, "finished_commit": C1})).await;
        assert_eq!(offered(&s, &task).await, a1);
        let (status, body) = request(&s, &task, &a1, F1, Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let op = lifecycle_done(&app, &body["data"], "tasks.request_changes").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
        let correction = conn.last();
        assert!(correction["prompt"].as_str().unwrap().contains(F1), "{correction}");
        assert_eq!(show(&s, &task).await["status"], "running");
        deliver_and_approve(&app, &conn, instance, C2).await;
        let a2 = offered(&s, &task).await;
        assert_ne!(a2, a1);
        let held = show(&s, &task).await;
        assert_eq!(held["mode"], "interactive", "{held}");
        assert_eq!(held["corrections"][0]["candidate_commit"], C2, "{held}");
        // The round kept the finished interactive state, so the new approval is not mistaken for editing.
        let finished = db::sql("SELECT json_extract(state, '$.interactive.finished_commit') FROM task_workflows WHERE task_id = ?1")
            .unwrap().bind(task.as_i64().unwrap()).scalar::<String>().await.unwrap();
        assert_eq!(finished.as_deref(), Some(C1));
        unpublished(&s, &task).await;
    })
    .await;
}

/// Records that `task`'s approval of [`C1`] was published as pull request 7, as a finished release leaves it.
async fn publish_c1(task: &Value) {
    set("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, '{\"number\": 7, \"url\": \"https://github.com/acme/shop/pull/7\", \"commit\": \"c111111111111111111111111111111111111111\"}')", task).await;
    set(
        "UPDATE tasks SET release_started_at = '2026-12-15 00:00:00+00:00' WHERE id = ?1",
        task,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_published_approval_is_offered_while_asleep_and_refused_while_ineligible() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = gateway(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "deliverables": command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        publish_c1(&task).await;
        let copy = i64::try_from(instance).unwrap();
        db::instances::set_power(copy, "asleep", Utc::now()).await.unwrap();
        let shown = show(&s, &task).await;
        assert_eq!(shown["hub"]["power"], "asleep", "{shown}");
        assert_eq!(actions(&shown)[..3], ["complete", "cancel", "request_changes"], "{shown}");
        let a1 = shown["hub"]["review_approval_id"].clone();
        assert!(a1.as_str().is_some_and(|id| !id.is_empty()), "{shown}");

        // Ineligible requests change nothing.
        let ops = count("SELECT COUNT(*) FROM operations").await;
        let (status, body) = request(&s, &task, &json!("old"), F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.approval_stale"), "{body}");
        for (busy, undo) in [
            // A publication of the approval is running.
            (
                "UPDATE task_workflows SET state = json_set(state, '$.publish_operation', '0195e6a0-0000-7000-8000-000000000001') WHERE task_id = ?1",
                "UPDATE task_workflows SET state = json_set(state, '$.publish_operation', json('null')) WHERE task_id = ?1",
            ),
            // The pull request merged.
            (
                "UPDATE tasks SET merged_at = '2026-12-15 00:00:00+00:00' WHERE id = ?1",
                "UPDATE tasks SET merged_at = NULL WHERE id = ?1",
            ),
            (
                "UPDATE tasks SET attention_reason = 'pull_request_merged', attention_since = '2026-12-15 00:00:00+00:00' WHERE id = ?1",
                "UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1",
            ),
        ] {
            set(busy, &task).await;
            refused(&s, &task, &a1, "tasks.publication_started").await;
            set(undo, &task).await;
        }
        for status in ["todo", "running", "completed", "cancelled"] {
            db::sql("UPDATE tasks SET status = ?2 WHERE id = ?1").unwrap()
                .bind(task.as_i64().unwrap()).bind(status).statement().await.unwrap();
            let (code_status, body) = request(&s, &task, &a1, F1, Uuid::new_v4()).await;
            assert_eq!((code_status, code(&body)), (StatusCode::CONFLICT, "tasks.not_correctable"), "{status}: {body}");
        }
        set("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1", &task).await;
        assert_eq!(count("SELECT COUNT(*) FROM operations").await, ops, "refusals start nothing");
        assert_eq!(show(&s, &task).await["hub"]["review_approval_id"], a1);

        // Without a live GitHub answer that the pull request is still open on the approved head, nothing is recorded.
        // The admitted round runs in `api::extensions::tests::tasks_merge`.
        let (status, body) = request(&s, &task, &a1, F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::SERVICE_UNAVAILABLE, "github.unavailable"), "{body}");
        assert_eq!(show(&s, &task).await["corrections"], json!([]));
    })
    .await;
}

#[path = "tasks_merged_held_tests.rs"]
mod tasks_merged_held_tests;

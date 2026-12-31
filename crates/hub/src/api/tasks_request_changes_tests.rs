//! `task:request-changes` on disposable fixtures over the Hub's HTTP API and MCP, with a fake node whose Conn
//! deduplicates turns by their client request ID and checks every candidate. Every approval publishes, so a request acts
//! only on the head its open pull request carries:
//! - an approval not yet published, or one whose pull request carries another head or whose republication failed, is
//!   neither offered nor accepted;
//! - refusals with no side effects: unauthorized, legacy body without `head_sha`, subtask, unknown task, interactive
//!   while still edited, copy gone;
//! - a published head offered on a sleeping copy, with a stale head, busy, merged or ended tasks and a pull request
//!   GitHub cannot confirm refused.
//!
//! The admitted fixup round on the published pull request runs in `api::extensions::tests::tasks_merge`.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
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
const F1: &str =
    "Return 404, not 500, when the Project is missing.\n  Keep the message: \"no such project\".";

/// Conn on the task's copy: one thread per agent conversation, one run per client request ID.
#[derive(Default)]
struct FakeConn {
    turns: Mutex<HashMap<String, (String, String)>>,
    /// Each turn Conn accepted, once per client request ID.
    deliveries: Mutex<Vec<Value>>,
    threads: AtomicUsize,
    events: AtomicUsize,
}

impl FakeConn {
    fn turn(&self, params: &Value) -> Result<Value, ActionError> {
        let mut wire = params.clone();
        if params["target"]["type"] == "review" {
            assert!(params["target"]["commit"].is_string());
            wire["target"] = params["target"]["target"].clone();
        }
        let params = &wire;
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
                            "mcp:review:reviewer"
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
    app_on(conn, Arc::default())
}

/// [`app`] whose node runs a Mac agent from before `instance.wake_task` while `old_agent` is set: it refuses the kind it
/// does not know and touches nothing, and its `instance.wake` succeeds whatever files the order names.
fn app_on(conn: Arc<FakeConn>, old_agent: Arc<AtomicBool>) -> Application {
    crate::app::testing_mcp_with(move |state| {
        let conn = Arc::clone(&conn);
        let old_agent = Arc::clone(&old_agent);
        let agent = Agent::new(move |kind, params| match kind {
            action::INSTANCE_WAKE_TASK if old_agent.load(Ordering::SeqCst) => {
                Err(ActionError::coded(
                    "node.unsupported_platform",
                    format!("action {kind} is not supported on macos"),
                ))
            }
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => conn.turn(params),
            rpc::kind::TASK_METRICS => {
                let thread = params["thread_id"].as_str().unwrap();
                Ok(json!({
                    "usage": {"Ok": super::usage_sample(thread, 1, None)},
                    "line_diff": {"Ok": {"threadId": thread, "turns": 1, "files": 1, "additions": 1, "deletions": 0}},
                }))
            }
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "checks green")),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            action::INSTANCE_SLEEP_FROZEN => Err(super::sleep_refused()),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

fn delivery(commit: &str) -> Value {
    json!({
        "candidate_commit": commit,
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "Targeted checks passed.",
    })
}

fn approval(commit: &str) -> Value {
    json!({
        "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verdict": "approved", "commit": commit, "blocking_findings": [],
        "title": "Fix the missing Project answer", "body": "Reviewed.",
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
    db::instances::restrict_guest(instance.id, db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    db::conn::reserve(instance.id, NODE, "10.44.0.20", (3800, 3899), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(&name)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    u64::try_from(instance.id).unwrap()
}

/// A test Hub with Tasks, one Project and its node.
async fn hub(app: &Application) -> (TestState, i64) {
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
    let check = settle_check(app, last_check().await).await;
    if check.status == db::Status::Succeeded {
        super::resume_legacy_review(app, instance).await;
    }
    check
}

/// Delivers `commit`, then the reviewer approves it.
async fn deliver_and_approve(app: &Application, conn: &FakeConn, instance: u64, commit: &str) {
    let check = deliver(app, conn, instance, commit).await;
    assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
    let review = conn.last();
    assert!(
        conn.thread(&review).starts_with("mcp:review:reviewer"),
        "{review}"
    );
    conn.finish(instance, &review, approval(commit)).await;
}

async fn request(
    s: &TestState,
    task: &Value,
    head: &Value,
    feedback: &str,
    id: Uuid,
) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        &format!("{T}/{task}/request-changes"),
        Some(json!({"head_sha": head, "feedback": feedback, "request_id": id})),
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

/// The published head `task:show` offers, after checking that it is offered with complete and cancel and that the
/// deprecated approval identifier is still named next to it.
async fn offered(s: &TestState, task: &Value) -> Value {
    let shown = show(s, task).await;
    assert_eq!(shown["status"], "waiting_for_review", "{shown}");
    let mut expected = vec!["complete", "cancel", "request_changes"];
    if shown["hub"]["instance_state"] == "asleep" {
        expected.push("wake");
    }
    assert_eq!(actions(&shown), expected, "{shown}");
    assert!(
        shown["hub"]["review_approval_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{shown}"
    );
    shown["hub"]["head_sha"].clone()
}

async fn set(sql: &'static str, task: &Value) {
    db::sql(sql)
        .unwrap()
        .bind(task.as_i64().unwrap())
        .statement()
        .await
        .unwrap();
}

/// A refused request leaves the approval exactly as it was, and the read no longer offers it while ineligible.
async fn refused(s: &TestState, task: &Value, head: &Value, expected: &str) {
    let shown = show(s, task).await;
    assert!(
        !actions(&shown).contains(&"request_changes".to_owned()),
        "{shown}"
    );
    assert_eq!(shown["hub"]["head_sha"], Value::Null, "{shown}");
    assert_eq!(shown["hub"]["review_approval_id"], Value::Null, "{shown}");
    let (status, body) = request(s, task, head, F1, Uuid::new_v4()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, expected),
        "{body}"
    );
    let after = show(s, task).await;
    assert_eq!(after["status"], "waiting_for_review");
    assert_eq!(after["corrections"], json!([]));
}

/// The approval `task`'s workflow holds, which no read offers until it is published.
async fn current_approval(task: &Value) -> Value {
    let id = db::sql(
        "SELECT json_extract(state, '$.review_approval_id') FROM task_workflows WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task.as_i64().unwrap())
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap();
    json!(id)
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

/// Waits until the automatic publication the approval started has settled. The fake node exports no task branch, so it
/// fails and flags `publish_failed`.
async fn publication_failed(s: &TestState, task: &Value) -> Value {
    for _ in 0..500 {
        let shown = show(s, task).await;
        if shown["attention"]["reason"] == "publish_failed" {
            return shown;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the publication did not settle: {}", show(s, task).await);
}

/// Every approval publishes, so none is held for a correction: until the task's pull request carries it, the approval is
/// neither offered nor accepted. Once published, a subtask, an unknown task, a caller without Hub access, a copy that
/// is gone and an interactive task still edited are refused with no side effects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unpublished_approval_is_refused_and_ineligible_requests_change_nothing() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = create_unqueued(&s, json!({
 "project_id":project,"title":"Fix","brief":READY,"status":"todo","objectives":command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C2).await;
        let approval = current_approval(&task).await;
        let head = json!(C2);
        let ops = count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.request_changes'").await;

        // The approval's publication started at once; until a pull request carries it, nothing is offered and the
        // request is refused: the task has no open published pull request.
        let failed = publication_failed(&s, &task).await;
        assert_eq!(failed["pull_request"], Value::Null, "{failed}");
        refused(&s, &task, &head, "tasks.pull_request_not_open").await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL, attention_message = NULL WHERE id = ?1", &task).await;
        refused(&s, &task, &head, "tasks.pull_request_not_open").await;
        let (result, is_error) = tool(&s, "task-request-changes", json!({
            "task": task, "head_sha": head, "feedback": F1, "request_id": Uuid::new_v4(),
        })).await;
        assert!(is_error && result["error"]["code"] == "tasks.pull_request_not_open", "{result}");

        let historical = super::historical_child(&task, 1).await;
        let slices = show(&s, &task).await["subtasks"].clone();
        let subtask = &historical;
        let (status, body) = request(&s, subtask, &head, F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.subtask_lifecycle"), "{body}");
        let (status, body) = request(&s, &json!(999_999), &head, F1, Uuid::new_v4()).await;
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
        // An unauthorized caller is refused before its body is read, even a valid one for an offered head.
        let response = s
            .app
            .request(Method::POST, format!("{T}/{task}/request-changes"))
            .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 81))
            .json(json!({"head_sha": C2, "feedback": F1, "request_id": Uuid::new_v4()}))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // A pull request whose head is another commit does not carry the approval.
        set("INSERT INTO task_publications (task_id, pull_request) VALUES (?1, '{\"number\": 7, \"url\": \"https://github.com/acme/shop/pull/7\", \"commit\": \"c111111111111111111111111111111111111111\"}')", &task).await;
        refused(&s, &task, &head, "tasks.publication_started").await;
        // Published on the approved head: offered, with the deprecated approval identifier still named.
        set("UPDATE task_publications SET pull_request = json_set(pull_request, '$.commit', 'c222222222222222222222222222222222222222') WHERE task_id = ?1", &task).await;
        assert_eq!(offered(&s, &task).await, head);
        assert_eq!(show(&s, &task).await["hub"]["review_approval_id"], approval);
        // The hosted Tasks panel's legacy body names only the approval: refused before any replay or record, never
        // bound to the live head, over HTTP and MCP.
        let legacy = Uuid::new_v4();
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/request-changes"), Some(json!({
            "request_id": legacy, "review_approval_id": approval, "feedback": F1,
        }))).await;
        assert_eq!((status, code(&body)), (StatusCode::UNPROCESSABLE_ENTITY, "tasks.head_sha_required"), "{body}");
        let (result, is_error) = tool(&s, "task-request-changes", json!({
            "task": task, "review_approval_id": approval, "feedback": F1, "request_id": legacy,
        })).await;
        assert!(is_error && result["error"]["code"] == "tasks.head_sha_required", "{result}");
        // A head that is not the open pull request's is stale.
        refused_offered(&s, &task, &json!(C1), "tasks.head_moved").await;
        // A failed republication is refused until it is published again.
        set("UPDATE tasks SET attention_reason = 'publish_failed', attention_since = '2026-12-15 00:00:00+00:00' WHERE id = ?1", &task).await;
        refused(&s, &task, &head, "tasks.publication_started").await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1", &task).await;
        set("UPDATE instances SET status = 'failed' WHERE id = (SELECT instance_id FROM task_instances WHERE task_id = ?1)", &task).await;
        refused(&s, &task, &head, "tasks.instance_unavailable").await;
        set("UPDATE instances SET status = 'active' WHERE id = (SELECT instance_id FROM task_instances WHERE task_id = ?1)", &task).await;
        // A task still in its edit loop is refused; after `task:finish` it is offered as any other.
        set("UPDATE tasks SET mode = 'interactive' WHERE id = ?1", &task).await;
        interactive_state(&task, &json!({"turns": 1})).await;
        refused(&s, &task, &head, "tasks.not_correctable").await;
        interactive_state(&task, &json!({"turns": 1, "finished_commit": C2})).await;
        assert_eq!(offered(&s, &task).await, head);
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.request_changes'").await,
            ops,
            "refusals start nothing"
        );
        assert_eq!(show(&s, &task).await["subtasks"], slices);
    })
    .await;
}

/// A refused request on an offered head leaves the task exactly as it was and still offered.
async fn refused_offered(s: &TestState, task: &Value, head: &Value, expected: &str) {
    let before = show(s, task).await;
    let (status, body) = request(s, task, head, F1, Uuid::new_v4()).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, expected),
        "{body}"
    );
    assert_eq!(show(s, task).await["hub"], before["hub"]);
    assert_eq!(show(s, task).await["corrections"], json!([]));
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
        let (s, project) = hub(&app).await;
        let task = create_unqueued(&s, json!({
            "project_id": project, "title": "Fix", "status": "todo", "brief": READY, "objectives":command(),
        })).await["id"].clone();
        let instance = started(&app, &s, project, &task).await;
        deliver_and_approve(&app, &conn, instance, C1).await;
        // The automatic publication fails on the fake node; the record below stands in for a later one that succeeded.
        publication_failed(&s, &task).await;
        set("UPDATE tasks SET attention_reason = NULL, attention_since = NULL, attention_message = NULL WHERE id = ?1", &task).await;
        publish_c1(&task).await;
        let copy = i64::try_from(instance).unwrap();
        db::instances::set_power(copy, "asleep", Utc::now()).await.unwrap();
        let shown = show(&s, &task).await;
        assert_eq!(shown["hub"]["power"], "asleep", "{shown}");
        assert_eq!(actions(&shown)[..3], ["complete", "cancel", "request_changes"], "{shown}");
        let h1 = shown["hub"]["head_sha"].clone();
        assert_eq!(h1, json!(C1), "{shown}");
        let a1 = shown["hub"]["review_approval_id"].clone();
        assert!(a1.as_str().is_some_and(|id| !id.is_empty()), "{shown}");

        // Ineligible requests change nothing.
        let ops = count("SELECT COUNT(*) FROM operations").await;
        let (status, body) = request(&s, &task, &json!(C2), F1, Uuid::new_v4()).await;
        assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "tasks.head_moved"), "{body}");
        for (busy, undo, expected) in [
            // A publication of the approval is running.
            (
                "UPDATE task_workflows SET state = json_set(state, '$.publish_operation', '0195e6a0-0000-7000-8000-000000000001') WHERE task_id = ?1",
                "UPDATE task_workflows SET state = json_set(state, '$.publish_operation', json('null')) WHERE task_id = ?1",
                "tasks.publication_started",
            ),
            // The pull request merged.
            (
                "UPDATE tasks SET merged_at = '2026-12-15 00:00:00+00:00' WHERE id = ?1",
                "UPDATE tasks SET merged_at = NULL WHERE id = ?1",
                "tasks.pull_request_not_open",
            ),
            (
                "UPDATE tasks SET attention_reason = 'pull_request_merged', attention_since = '2026-12-15 00:00:00+00:00' WHERE id = ?1",
                "UPDATE tasks SET attention_reason = NULL, attention_since = NULL WHERE id = ?1",
                "tasks.pull_request_not_open",
            ),
        ] {
            set(busy, &task).await;
            refused(&s, &task, &h1, expected).await;
            set(undo, &task).await;
        }
        for status in ["todo", "running", "completed", "cancelled"] {
            db::sql("UPDATE tasks SET status = ?2 WHERE id = ?1").unwrap()
                .bind(task.as_i64().unwrap()).bind(status).statement().await.unwrap();
            let (code_status, body) = request(&s, &task, &h1, F1, Uuid::new_v4()).await;
            assert_eq!((code_status, code(&body)), (StatusCode::CONFLICT, "tasks.not_correctable"), "{status}: {body}");
        }
        set("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1", &task).await;
        assert_eq!(count("SELECT COUNT(*) FROM operations").await, ops, "refusals start nothing");
        assert_eq!(show(&s, &task).await["hub"]["review_approval_id"], a1);

        // Without a live GitHub answer that the pull request is still open on the head, nothing is recorded. The
        // deprecated approval identifier next to the head is ignored. The admitted round runs in
        // `api::extensions::tests::tasks_merge`.
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task}/request-changes"), Some(json!({
            "head_sha": h1, "review_approval_id": "ignored", "feedback": F1, "request_id": Uuid::new_v4(),
        }))).await;
        assert_eq!((status, code(&body)), (StatusCode::SERVICE_UNAVAILABLE, "tasks.github_unavailable"), "{body}");
        assert_eq!(show(&s, &task).await["corrections"], json!([]));
    })
    .await;
}

#[path = "tasks_merged_held_tests.rs"]
mod tasks_merged_held_tests;

/// Starts `task` again while its task instance sleeps, and returns the `tasks.wake` Operation that ended.
async fn start_asleep(app: &Application, s: &TestState, task: &Value) -> db::Operation {
    const WAKES: &str = "SELECT COUNT(*) FROM operations WHERE kind = 'tasks.wake'";
    let before = count(WAKES).await;
    let (status, body) = call(s, Method::POST, &format!("{T}/{task}/start"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while count(WAKES).await == before {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the start asks for a wake");
    let id =
        db::sql("SELECT id FROM operations WHERE kind = 'tasks.wake' ORDER BY rowid DESC LIMIT 1")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
    let wake = settle_check(app, id.parse().unwrap()).await;
    crate::api::tests::task_settled(app, task).await;
    wake
}

/// The Hub is upgraded before the Mac's agent. A parked Mac task waits for the review of its repair, with F1 open. The
/// old agent never wakes the VM for it: no reviewer is dispatched, and the VM stays asleep, so every start asks for the
/// refresh again. Once the agent is current, the same checked commit is reviewed and F1 is decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_mac_agent_never_wakes_a_task_for_a_review_on_unrefreshed_tools() {
    let conn = Arc::new(FakeConn::default());
    let old_agent = Arc::new(AtomicBool::new(true));
    let app = app_on(Arc::clone(&conn), Arc::clone(&old_agent));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = create_unqueued(
            &s,
            json!({"project_id": project, "title": "Fix", "status": "todo", "brief": READY, "objectives": command()}),
        )
        .await["id"]
            .clone();
        let instance = started(&app, &s, project, &task).await;
        assert_eq!(deliver(&app, &conn, instance, C1).await.status, db::Status::Succeeded);
        let finding = json!({
            "id": "F1", "category": "regression", "description": "The 404 body lost its message.",
            "resolution_condition": "The 404 body has its message.",
        });
        conn.finish(
            instance,
            &conn.last(),
            json!({"verdict": "changes_requested", "commit": C1, "blocking_findings": [finding]}),
        )
        .await;
        assert_eq!(deliver(&app, &conn, instance, C2).await.status, db::Status::Succeeded);
        // The stale tools cannot report outcomes, so the review and its reminder leave F1 undecided.
        for _ in 0..2 {
            conn.finish(instance, &conn.last(), approval(C2)).await;
        }
        assert_eq!(show(&s, &task).await["attention"]["reason"], "missing_receipt");
        let copy = i64::try_from(instance).unwrap();
        super::settle_refused_park(&app, copy).await;
        db::node_settings::set_platform(NODE, "macos").await.unwrap();
        db::instances::set_vm_template(copy, "base").await.unwrap();
        db::instances::set_power(copy, "asleep", Utc::now()).await.unwrap();
        set("UPDATE task_instances SET host = (SELECT id FROM nodes WHERE name = 'correction-node'), slot_taken_at = NULL WHERE task_id = ?1", &task).await;

        let sent = conn.deliveries().len();
        let checks = show(&s, &task).await["evidence"]["checks"].clone();
        for attempt in 1..=2 {
            let wake = start_asleep(&app, &s, &task).await;
            assert_eq!(wake.error_code.as_deref(), Some("instance.wake_failed"), "{attempt}: {wake:?}");
            let shown = show(&s, &task).await;
            assert_eq!(shown["attention"]["reason"], "wake_failed", "{shown}");
            let message = shown["attention"]["message"].as_str().unwrap();
            for part in ["Orbit Agent on correction-node is too old", "orbit-agent Tool", "task:start"] {
                assert!(message.contains(part), "{part}: {message}");
            }
            assert_eq!(shown["hub"]["instance_state"], "asleep", "{shown}");
            assert_eq!(shown["evidence"]["checks"], checks);
            assert_eq!(shown["evidence"]["reviews"].as_array().unwrap().len(), 1, "{shown}");
            assert_eq!(conn.deliveries().len(), sent, "no reviewer is dispatched");
        }

        old_agent.store(false, Ordering::SeqCst);
        let wake = start_asleep(&app, &s, &task).await;
        assert_eq!(wake.status, db::Status::Succeeded, "{wake:?}");
        assert_eq!(conn.deliveries().len(), sent + 1);
        let runs = s.bus.agent().unwrap().runs();
        let review = runs.iter().rfind(|run| run.kind == rpc::kind::TASK_TURN).unwrap();
        assert_eq!(review.params["target"]["type"], "review");
        assert_eq!(review.params["target"]["commit"], C2);
        assert!(review.params["prompt"].as_str().unwrap().contains("F1 [regression]"));
        let wakes = |kind| runs.iter().filter(|run| run.kind == kind).count();
        assert_eq!((wakes(action::INSTANCE_WAKE_TASK), wakes(action::INSTANCE_WAKE)), (3, 0));

        let mut decided = approval(C2);
        decided["finding_outcomes"] =
            json!([{"id": "F1", "outcome": "resolved", "evidence": "The message is back."}]);
        // Handed in twice, it is still one review.
        let turn = conn.last();
        for _ in 0..2 {
            conn.finish(instance, &turn, decided.clone()).await;
        }
        let shown = show(&s, &task).await;
        assert_eq!(shown["evidence"]["checks"], checks);
        let reviews = shown["evidence"]["reviews"].as_array().unwrap();
        assert_eq!(reviews.len(), 2, "{shown}");
        assert_eq!(reviews[1]["verdict"], "approved");
        // The event counters have each verdict and each flag once, by its typed reason.
        let counters = db::counters::read().await.unwrap();
        let of = |series: &[orbit_extension::counters::Series<2>]| {
            let own = series.iter().filter(|one| one.labels[0] == project.to_string());
            own.map(|one| (one.labels[1].clone(), one.value)).collect::<Vec<_>>()
        };
        assert_eq!(of(&counters.reviews), [("approved".into(), 1), ("changes_requested".into(), 1)]);
        let flags = db::sql("SELECT reason, count(*) FROM task_attention_events GROUP BY reason ORDER BY reason");
        let flags = flags.unwrap().select().await.unwrap();
        let flags: Vec<(String, u64)> =
            flags.iter().map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap())).collect();
        assert!(flags.contains(&("missing_receipt".into(), 1)), "{flags:?}");
        assert_eq!(of(&counters.attention), flags);
    })
    .await;
}

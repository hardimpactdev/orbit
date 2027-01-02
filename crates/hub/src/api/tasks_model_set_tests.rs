//! `task:model-set` (`PUT /api/v1/tasks/{task}/models/{role}`) on disposable fixtures over the Hub's HTTP API, with a
//! fake node whose Conn deduplicates turns by their client request ID and records every `task:turn` request it receives:
//! - a task's choice reaches the next relay request of its role, verbatim, including a custom instance ID, a tiered
//!   model ID, an omitted effort and a restart, where the built-in profile used to be sent;
//! - the choice beats the Project default, which beats the built-in default;
//! - a change after turn one is a `Configure` of the same thread; an unchanged selection keeps sending `Existing`;
//!   earlier turns and the launch selection stay as they were;
//! - `expected_revision` refuses a stale edit and never overwrites a newer selection; a duplicate body is a no-op;
//! - a turn row is frozen once written: an unacknowledged request (lost reply or transport error) replays its recorded
//!   selection even after the choice changed, and only a request the Conn Server positively refused is re-resolved, on
//!   the same request ID, to `pending` and then `accepted`;
//! - two tasks that reuse one request UUID keep their own rows, selections and acceptance;
//! - a Conn Server's model or effort refusal stays a visible `turn_failed` with no fallback;
//! - refusals change nothing, and `task:start` takes no model policy;
//! - a guard an earlier Hub wrote for the task's Instance limits neither an edit nor a dispatch.
//!
//! The test on a live JetStream catalog is `#[ignore]`d; run it with `ORBIT_TEST_NATS_SERVER` set to a `nats-server` binary
//! and `--ignored`.

use std::collections::{HashMap, HashSet, VecDeque};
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

use super::runner::node;
use super::{
    READY, T, code, command, create, last_check, lifecycle_done, ready, settle_check, show,
};
use crate::api::tests::{TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db;

const NODE: &str = "model-node";
const C1: &str = "c111111111111111111111111111111111111111";
const C2: &str = "c222222222222222222222222222222222222222";
const MODEL_TEXT: &str = "The Conn Server does not offer gpt-x.";
const EFFORT_TEXT: &str = "The Conn Server does not offer ultra for gpt-5.5.";

/// Conn on the task's copy: one thread per agent conversation, one run per client request ID on its own Instance (two
/// Instances may reuse a request ID).
#[derive(Default)]
struct FakeConn {
    turns: Mutex<HashMap<String, (String, String)>>,
    /// Every `task:turn` request received, refused, lost and replayed ones included.
    received: Mutex<Vec<Value>>,
    /// Each turn Conn accepted, once per client request ID.
    deliveries: Mutex<Vec<Value>>,
    threads: AtomicUsize,
    events: AtomicUsize,
    /// Upcoming turns to refuse, as the Conn Server's coded refusal, before Conn records them.
    refuse: Mutex<VecDeque<(&'static str, &'static str)>>,
    /// Upcoming replies to lose after Conn recorded the turn.
    lose: AtomicUsize,
}

impl FakeConn {
    /// What Conn deduplicates a turn by: its Instance and client request ID.
    fn key(turn: &Value) -> String {
        format!(
            "{}:{}",
            turn["instance_id"],
            turn["request_id"].as_str().unwrap()
        )
    }

    fn turn(&self, params: &Value) -> Result<Value, ActionError> {
        let mut wire = params.clone();
        if params["target"]["type"] == "review" {
            assert!(params["target"]["commit"].is_string());
            wire["target"] = params["target"]["target"].clone();
        }
        let params = &wire;
        self.received.lock().unwrap().push(params.clone());
        if let Some((refusal, text)) = self.refuse.lock().unwrap().pop_front() {
            return Err(ActionError::coded(refusal, text));
        }
        let request = Self::key(params);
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
        if self
            .lose
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            return Err(ActionError::coded("conn.timeout", "The reply was lost."));
        }
        Ok(json!({"thread_id": thread, "run_id": run}))
    }

    fn deliveries(&self) -> Vec<Value> {
        self.deliveries.lock().unwrap().clone()
    }

    /// The last turn Conn accepted.
    fn last(&self) -> Value {
        self.deliveries().pop().unwrap()
    }

    fn received(&self) -> Vec<Value> {
        self.received.lock().unwrap().clone()
    }

    /// The models of every request received, in order.
    fn models(&self) -> Vec<Value> {
        self.received()
            .iter()
            .map(|turn| turn["target"]["model"].clone())
            .collect()
    }

    fn request_ids(&self) -> HashSet<String> {
        self.received()
            .iter()
            .map(|turn| turn["request_id"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The Conn thread that took `turn`.
    fn thread(&self, turn: &Value) -> String {
        self.turns.lock().unwrap()[&Self::key(turn)].0.clone()
    }

    /// Ends the accepted turn `turn` with `receipt`, as Conn reports it.
    async fn finish(&self, instance: u64, turn: &Value, receipt: Value) {
        let (thread, run) = self.turns.lock().unwrap()[&Self::key(turn)].clone();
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
        // The agent writes the receipt under the turn's handoff ID, its request ID.
        crate::api::tests::finish_handoff(
            NODE,
            &observation,
            &run,
            turn["request_id"].as_str().unwrap(),
            ReceiptFile::Present(receipt.to_string()),
        )
        .await;
    }
}

fn app(conn: Arc<FakeConn>) -> Application {
    app_on(conn, None)
}

/// The same Hub on a live NATS server (and so its real JetStream catalog) when `nats` is given.
fn app_on(conn: Arc<FakeConn>, nats: Option<async_nats::Client>) -> Application {
    crate::app::testing_builder(move |state| {
        if let Some(nats) = &nats {
            state.nats = nats.clone();
        }
        let conn = Arc::clone(&conn);
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => conn.turn(params),
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_METRICS => {
                let thread = params["thread_id"].as_str().unwrap();
                Ok(json!({
                    "usage": {"Ok": super::usage_sample(thread, 1, None)},
                    "line_diff": {"Ok": {"threadId": thread, "turns": 1, "files": 1, "additions": 1, "deletions": 0}},
                }))
            }
            action::INSTANCE_CHECK if params["objectives"][0]["id"]=="api" => {
                let project = !params["command"].is_null();
                assert!(!project || params["command"] == "make check");
                assert_eq!(params["objectives"],json!([{"id":"api","command":"test -f fixed","directory":"app"}]));
                let failed = params["candidate_commit"] == C1;
                let code = if failed {7} else {0};
                let mut answer = json!({"exit_code":code, "output":"raw project log", "objective_results":[{
                    "id":"api","status":if failed {"failed"} else {"passed"},"exit_code":code,
                    "seconds":0.25,"output":format!("{}\nTOKEN=synthetic-private-value\nchecked", "a".repeat(9000))
                }]});
                if failed && project {
                    answer["project_exit_code"] = json!(0);
                }
                if !failed {
                    // Nobody ordered this report when the Project has no command.
                    answer["report"] = json!({"status":"passed","exit_code":0,
                        "steps":[{"group":"rust","step":"test","result":"passed"}]});
                }
                Ok(answer)
            }
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "checks green")),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            action::INSTANCE_SLEEP_FROZEN => Err(super::sleep_refused()),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .create()
}

fn delivery(commit: &str) -> Value {
    json!({
        "candidate_commit": commit,
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "Targeted checks passed.",
    })
}

fn rejection(commit: &str) -> Value {
    let blocker = |id: &str| {
        json!({
            "id": id, "category": "regression", "description": "The 404 body lost its message.",
            "resolution_condition": "The 404 body has its message.",
        })
    };
    json!({"verdict": "changes_requested", "commit": commit, "blocking_findings": [blocker("F1"), blocker("F2")]})
}

/// The review of a repair that resolved one of [`rejection`]'s two blockers, so another repair follows.
fn progress(commit: &str) -> Value {
    json!({
        "verdict": "changes_requested", "commit": commit, "blocking_findings": [],
        "finding_outcomes": [
            {"id": "F1", "outcome": "resolved", "evidence": "The message is back."},
            {"id": "F2", "outcome": "still_blocking", "evidence": "The second route lacks it."},
        ],
    })
}

/// A model as the relay carries it: the typed `effort` is absent when none was chosen, and no driver option exists.
fn sel(instance: &str, model: &str, effort: Option<&str>) -> Value {
    let mut selection = json!({"instance_id": instance, "model": model});
    if let Some(effort) = effort {
        selection["effort"] = json!(effort);
    }
    selection
}

/// The built-in default of `role`.
fn builtin(role: &str) -> Value {
    let effort = if role == "reviewer" { "high" } else { "medium" };
    sel("claudeAgent", "claude-opus-5-5", Some(effort))
}

/// A `task:model-set` body.
fn body(instance: &str, model: &str, effort: Option<&str>, revision: u64) -> Value {
    let mut body = json!({
        "provider_instance_id": instance, "model": model, "expected_revision": revision,
    });
    if let Some(effort) = effort {
        body["effort"] = json!(effort);
    }
    body
}

async fn put(s: &TestState, task: &Value, role: &str, body: Value) -> (StatusCode, Value) {
    call(
        s,
        Method::PUT,
        &format!("{T}/{task}/models/{role}"),
        Some(body),
    )
    .await
}

/// A `task:model-set` that must succeed; the record it returns.
async fn set(s: &TestState, task: &Value, role: &str, body: Value) -> Value {
    let (status, reply) = put(s, task, role, body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply["data"].clone()
}

/// The task's agent for `role`, as the agents view shows it.
async fn agent(s: &TestState, task: &Value, role: &str) -> Value {
    let (status, reply) = call(s, Method::GET, &format!("{T}/{task}/agents"), None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    reply["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["role"] == role)
        .cloned()
        .unwrap_or_else(|| panic!("no {role} agent in {reply}"))
}

/// The selection an agent's thread was launched with.
fn launch(agent: &Value) -> Value {
    sel(
        agent["provider"].as_str().unwrap(),
        agent["model"].as_str().unwrap(),
        agent["effort"].as_str(),
    )
}

/// The selections of an agent's turns, oldest first.
fn history(agent: &Value) -> Vec<Value> {
    agent["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| {
            assert!(turn["created_at"].is_string(), "{turn}");
            sel(
                turn["provider_instance_id"].as_str().unwrap(),
                turn["model"].as_str().unwrap(),
                turn["effort"].as_str(),
            )
        })
        .collect()
}

async fn rows() -> i64 {
    db::sql("SELECT COUNT(*) FROM task_agent_turns")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// The stored turn row of `request` when one agent has it: `provider/model/effort/state`.
async fn row(request: &str) -> Option<String> {
    db::sql(
        "SELECT provider || '/' || model || '/' || COALESCE(effort, '-') || '/' || state
         FROM task_agent_turns WHERE request_id = ?1",
    )
    .unwrap()
    .bind(request.to_owned())
    .scalar::<String>()
    .await
    .unwrap()
}

/// The stored turn row of `request` on the `role` agent of `task`: `provider/model/effort/state`.
async fn row_of(task: &Value, role: &str, request: &str) -> Option<String> {
    db::sql(
        "SELECT t.provider || '/' || t.model || '/' || COALESCE(t.effort, '-') || '/' || t.state
         FROM task_agent_turns t JOIN task_agents a ON a.id = t.agent_id
         WHERE a.task_id = ?1 AND a.role = ?2 AND t.request_id = ?3",
    )
    .unwrap()
    .bind(task.as_i64().unwrap())
    .bind(role.to_owned())
    .bind(request.to_owned())
    .scalar::<String>()
    .await
    .unwrap()
}

/// The states of an agent's turns, oldest first.
fn states(agent: &Value) -> Vec<String> {
    agent["turns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|turn| turn["state"].as_str().unwrap().to_owned())
        .collect()
}

/// How many role selections the task holds of its own.
async fn overrides(task: &Value) -> i64 {
    db::sql("SELECT COUNT(*) FROM task_role_models WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// The task's own active restricted copy on [`NODE`], as provisioning leaves it.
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
    db::sql(
        "INSERT INTO task_instances (task_id, name, instance_id, host) VALUES (?1, ?2, ?3, (SELECT id FROM nodes WHERE name = ?4))",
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

/// A test Hub with Tasks, one Project and its node.
async fn hub(app: &Application) -> (TestState, i64) {
    let (s, project) = ready(app).await;
    node(&s, NODE, "linux", true).await;
    (s, project)
}

/// A todo task that is ready to start.
async fn todo(s: &TestState, project: i64, title: &str) -> Value {
    super::create_unqueued(
        s,
        json!({"project_id": project, "title": title, "status": "todo", "brief": READY, "objectives":command()}),
    )
    .await["id"]
        .clone()
}

/// `task:start`, and its provisioning when accepted.
async fn begin(
    app: &Application,
    s: &TestState,
    task: &Value,
    start: Option<Value>,
) -> (StatusCode, Value) {
    let (status, reply) = call(s, Method::POST, &format!("{T}/{task}/start"), start).await;
    if status == StatusCode::ACCEPTED {
        lifecycle_done(app, &reply["data"], "tasks.provision").await;
    }
    (status, reply)
}

/// Starts `task` on its copy and returns the copy's ID.
async fn started(app: &Application, s: &TestState, project: i64, task: &Value) -> u64 {
    let instance = copy(project, task.as_i64().unwrap()).await;
    let (status, reply) = begin(app, s, task, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    super::task_settled(app, task).await;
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

/// A restart: pending Operations resume and the extension reconciles; background parks end first.
async fn restart(app: &Application) {
    let state = app.resolve::<crate::AppState>().await;
    crate::operations::resume(&state).await.unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    crate::extensions::settle_background().await;
}

/// A task's choice, set before it starts, reaches the first relay request of each role exactly as sent: a custom
/// instance ID, a tiered model ID verbatim and no effort or an explicit one, with no driver option. It survives a
/// restart, and the built-in profile no longer decides. (On the base this sent `claudeAgent/claude-opus-5-5`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_choice_reaches_the_next_relay_request_of_its_role_and_survives_a_restart() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        // In backlog, so the restart's sweep of todo tasks does not start it.
        let (status, reply) = create(
            &s,
            json!({"project_id": project, "title": "Fix", "brief": READY, "objectives":command()}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{reply}");
        let task = reply["data"]["id"].clone();

        let first = set(
            &s,
            &task,
            "implementer",
            body("claude-work", "claude-opus-5-5[1m]", None, 0),
        )
        .await;
        assert_eq!(first["task_id"], task);
        assert_eq!(first["role"], "implementer");
        assert_eq!(first["provider_instance_id"], "claude-work");
        assert_eq!(first["model"], "claude-opus-5-5[1m]");
        assert_eq!(first["effort"], Value::Null);
        assert_eq!(first["source"], "task");
        assert_eq!(first["revision"], 1);
        assert!(first["updated_at"].is_string(), "{first}");
        let reviewer = set(
            &s,
            &task,
            "reviewer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        assert_eq!(reviewer["role"], "reviewer");
        assert_eq!(reviewer["effort"], "high");
        assert_eq!(reviewer["revision"], 1);

        // A restart keeps the record: the same body again answers it unchanged.
        restart(&app).await;
        let again = set(
            &s,
            &task,
            "implementer",
            body("claude-work", "claude-opus-5-5[1m]", None, 0),
        )
        .await;
        assert_eq!(
            again, first,
            "a duplicate is the same record, same updated_at"
        );

        super::move_to_todo_unqueued(&s, &task).await;
        let instance = started(&app, &s, project, &task).await;
        let turn = conn.last();
        assert_eq!(turn["target"]["type"], "new", "{turn}");
        assert_eq!(
            turn["target"]["model"],
            sel("claude-work", "claude-opus-5-5[1m]", None),
            "{turn}"
        );

        // The next role request carries the reviewer's own choice.
        let check = deliver(&app, &conn, instance, C1).await;
        assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
        let review = conn.last();
        assert_eq!(review["target"]["type"], "new", "{review}");
        assert_eq!(
            review["target"]["model"],
            sel("codex-work", "gpt-x", Some("high")),
            "{review}"
        );
    })
    .await;
}

/// The task's choice beats the Project default, which beats the built-in default, per role.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_choice_beats_the_project_default_which_beats_the_built_in_default() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;

        let plain = todo(&s, project, "Plain").await;
        started(&app, &s, project, &plain).await;
        assert_eq!(conn.last()["target"]["model"], builtin("implementer"));

        let (status, reply) = call(&s, Method::PATCH, "/api/v1/projects/shop", Some(json!({"task_models": {
            "implementer": {"provider_instance_id": "codex-work", "model": "gpt-5.5", "effort": "low"},
            "reviewer": {"provider_instance_id": "codex-work", "model": "gpt-5.5", "effort": "high"},
        }}))).await;
        assert_eq!(status, StatusCode::OK, "{reply}");

        let defaulted = todo(&s, project, "Defaulted").await;
        let instance = started(&app, &s, project, &defaulted).await;
        assert_eq!(conn.last()["target"]["model"], sel("codex-work", "gpt-5.5", Some("low")));
        assert_eq!(deliver(&app, &conn, instance, C1).await.status, db::Status::Succeeded);
        assert_eq!(conn.last()["target"]["model"], sel("codex-work", "gpt-5.5", Some("high")));

        let own = todo(&s, project, "Own").await;
        set(&s, &own, "implementer", body("claude-work", "claude-opus-5-5[1m]", None, 0)).await;
        started(&app, &s, project, &own).await;
        assert_eq!(conn.last()["target"]["model"], sel("claude-work", "claude-opus-5-5[1m]", None));
    })
    .await;
}

/// After turn one, a changed choice reconfigures the same thread for the next turn only: earlier turns and the launch
/// selection stay as they were, a later change replaces every field, and an unchanged selection keeps sending
/// `Existing`. The other role is unaffected and keeps the built-in default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_turn_one_configures_the_thread_and_never_rewrites_history() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let instance = started(&app, &s, project, &task).await;
        let first = conn.last();
        assert_eq!(first["target"]["model"], builtin("implementer"));
        let thread = conn.thread(&first);
        let before = agent(&s, &task, "implementer").await;
        assert_eq!(launch(&before), builtin("implementer"));
        assert_eq!(history(&before), [builtin("implementer")]);

        // A choice, its duplicate, then a different one that updates every field (the effort goes back to none).
        let x = set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        assert_eq!(
            set(
                &s,
                &task,
                "implementer",
                body("codex-work", "gpt-x", Some("high"), 1)
            )
            .await,
            x
        );
        let y = set(
            &s,
            &task,
            "implementer",
            body("codex-alt", "gemini-3-pro-high", None, 1),
        )
        .await;
        assert_eq!(y["revision"], 2);
        assert_eq!(y["provider_instance_id"], "codex-alt");
        assert_eq!(y["model"], "gemini-3-pro-high");
        assert_eq!(y["effort"], Value::Null);
        assert!(y["updated_at"].as_str().unwrap() >= x["updated_at"].as_str().unwrap());
        // Nothing was sent yet: the choice applies to the next request.
        assert_eq!(conn.received().len(), 1);

        // Turn two: the reviewer (built-in) rejects, so the implementer's next turn reconfigures its own thread.
        assert_eq!(
            deliver(&app, &conn, instance, C1).await.status,
            db::Status::Succeeded
        );
        let review = conn.last();
        assert_eq!(review["target"]["type"], "new");
        assert_eq!(review["target"]["model"], builtin("reviewer"));
        conn.finish(instance, &review, rejection(C1)).await;
        let second = conn.last();
        assert_eq!(second["target"]["type"], "configure", "{second}");
        assert_eq!(second["target"]["thread_id"], json!(thread));
        assert_eq!(
            second["target"]["model"],
            sel("codex-alt", "gemini-3-pro-high", None),
            "{second}"
        );
        let after = agent(&s, &task, "implementer").await;
        assert_eq!(
            launch(&after),
            builtin("implementer"),
            "the launch selection never changes"
        );
        assert_eq!(
            history(&after),
            [
                builtin("implementer"),
                sel("codex-alt", "gemini-3-pro-high", None)
            ]
        );
        assert_eq!(
            after["turns"][0], before["turns"][0],
            "the first turn is untouched"
        );

        // Turn three: nothing changed since turn two, so the thread is only continued. The reviewer gets a fresh conversation.
        assert_eq!(
            deliver(&app, &conn, instance, C2).await.status,
            db::Status::Succeeded
        );
        let rereview = conn.last();
        assert_eq!(rereview["target"]["type"], "new", "{rereview}");
        assert_ne!(conn.thread(&rereview), conn.thread(&review));
        conn.finish(instance, &rereview, progress(C2)).await;
        let third = conn.last();
        assert_eq!(third["target"]["type"], "existing", "{third}");
        assert_eq!(third["target"]["thread_id"], json!(thread));
        let last = agent(&s, &task, "implementer").await;
        assert_eq!(history(&last).len(), 3);
        assert_eq!(
            history(&last)[2],
            sel("codex-alt", "gemini-3-pro-high", None)
        );
        assert_eq!(
            history(&agent(&s, &task, "reviewer").await),
            [builtin("reviewer"), builtin("reviewer")]
        );
    })
    .await;
}

/// `expected_revision` guards the edit: a stale edit is refused with the current revision and never overwrites a newer
/// selection, a duplicate body is a no-op whatever its revision says, and the revision is required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_edit_never_overwrites_a_newer_selection() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let a = set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("high"), 0),
        )
        .await;
        assert_eq!(a["revision"], 1);

        // Two editors read revision 1... here the second reads 0 and is already late.
        let (status, reply) = put(
            &s,
            &task,
            "implementer",
            body("codex-alt", "gpt-x", None, 0),
        )
        .await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "tasks.model_revision_conflict"),
            "{reply}"
        );
        assert_eq!(reply["error"]["details"]["current_revision"], 1, "{reply}");
        // The same body as the current one answers unchanged, even with a stale revision.
        assert_eq!(
            set(
                &s,
                &task,
                "implementer",
                body("codex-work", "gpt-5.5", Some("high"), 0)
            )
            .await,
            a
        );

        let b = set(
            &s,
            &task,
            "implementer",
            body("codex-alt", "gpt-x", None, 1),
        )
        .await;
        assert_eq!(b["revision"], 2);
        let (status, reply) = put(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("high"), 1),
        )
        .await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "tasks.model_revision_conflict"),
            "{reply}"
        );
        assert_eq!(reply["error"]["details"]["current_revision"], 2, "{reply}");
        assert_eq!(
            set(
                &s,
                &task,
                "implementer",
                body("codex-alt", "gpt-x", None, 2)
            )
            .await,
            b
        );
        // The reviewer's revision is its own.
        let (status, reply) = put(&s, &task, "reviewer", body("codex-alt", "gpt-x", None, 1)).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "tasks.model_revision_conflict"),
            "{reply}"
        );
        assert_eq!(reply["error"]["details"]["current_revision"], 0, "{reply}");

        // Only the newer selection is ever sent.
        started(&app, &s, project, &task).await;
        assert_eq!(
            conn.last()["target"]["model"],
            sel("codex-alt", "gpt-x", None)
        );
    })
    .await;
}

/// A `Configure` the Conn Server refuses is not accepted: the task shows the refusal, the next request configures the
/// thread again with the new selection (never `Existing`), the retry's turn row is its own and ends accepted, and the
/// unchanged selection after that continues the thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_configure_is_sent_again_with_the_new_selection_never_as_existing() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let instance = started(&app, &s, project, &task).await;
        let thread = conn.thread(&conn.last());
        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        assert_eq!(
            deliver(&app, &conn, instance, C1).await.status,
            db::Status::Succeeded
        );
        let review = conn.last();

        conn.refuse
            .lock()
            .unwrap()
            .push_back((rpc::TASK_MODEL_REFUSED, MODEL_TEXT));
        conn.finish(instance, &review, rejection(C1)).await;
        let refused = conn.received().pop().unwrap();
        assert_eq!(refused["target"]["type"], "configure", "{refused}");
        assert_eq!(
            refused["target"]["model"],
            sel("codex-work", "gpt-x", Some("high"))
        );
        let shown = show(&s, &task).await;
        assert_eq!(shown["attention"]["reason"], "turn_failed", "{shown}");
        assert_eq!(
            shown["attention"]["message"],
            format!("model_refused {MODEL_TEXT}"),
            "{shown}"
        );
        assert_eq!(
            conn.last()["request_id"],
            review["request_id"],
            "Conn accepted nothing after the refusal"
        );
        assert_eq!(
            row(refused["request_id"].as_str().unwrap())
                .await
                .as_deref(),
            Some("codex-work/gpt-x/high/refused"),
            "the Conn Server positively refused it"
        );

        // The user chooses again and retries: the thread is configured again, with the new selection.
        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("low"), 1),
        )
        .await;
        crate::extensions::settle_background().await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let retry = conn.received().pop().unwrap();
        assert_eq!(retry["target"]["type"], "configure", "{retry}");
        assert_eq!(retry["target"]["thread_id"], json!(thread));
        assert_eq!(
            retry["target"]["model"],
            sel("codex-work", "gpt-5.5", Some("low")),
            "{retry}"
        );
        assert_eq!(conn.last()["request_id"], retry["request_id"]);
        assert_eq!(
            retry["request_id"], refused["request_id"],
            "the corrected retry keeps the request ID"
        );
        assert_eq!(show(&s, &task).await["needs_attention"], false);
        let accepted = row(retry["request_id"].as_str().unwrap()).await;
        assert_eq!(
            accepted.as_deref(),
            Some("codex-work/gpt-5.5/low/accepted"),
            "the refused row was re-resolved to the new choice and is accepted"
        );
        assert_eq!(
            states(&agent(&s, &task, "implementer").await),
            ["accepted", "accepted"]
        );
        assert_eq!(
            rows().await,
            i64::try_from(conn.request_ids().len()).unwrap(),
            "one row per request"
        );

        // The accepted selection is now the thread's: the next implementer turn only continues it.
        assert_eq!(
            deliver(&app, &conn, instance, C2).await.status,
            db::Status::Succeeded
        );
        conn.finish(instance, &conn.last(), progress(C2)).await;
        let next = conn.last();
        assert_eq!(next["target"]["type"], "existing", "{next}");
        assert_eq!(next["target"]["thread_id"], json!(thread));
    })
    .await;
}

/// A reply lost after Conn took the turn is resent with its request ID: Conn answers it once, the Hub adds no turn
/// row for the replay, and the one row ends accepted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_relay_request_adds_no_turn_row() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        set(
            &s,
            &task,
            "reviewer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        let instance = started(&app, &s, project, &task).await;

        conn.lose.store(1, Ordering::SeqCst);
        deliver(&app, &conn, instance, C1).await;
        let reviews = conn.deliveries().len();
        let shown = show(&s, &task).await;
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert!(shown["attention"].is_null(), "{shown}");
        assert_eq!(
            db::sql(
                "SELECT COUNT(*) FROM task_retries WHERE task_id = ?1 AND kind = 'turn_dispatch'"
            )
            .unwrap()
            .bind(task.as_i64().unwrap())
            .scalar::<i64>()
            .await
            .unwrap(),
            Some(1)
        );
        let lost = conn.last();
        assert_eq!(
            rows().await,
            2,
            "the implementer's turn and the reviewer's attempt"
        );
        assert_eq!(
            row(lost["request_id"].as_str().unwrap()).await.as_deref(),
            Some("codex-work/gpt-x/high/pending"),
            "sent, outcome unknown"
        );

        restart(&app).await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(
            conn.deliveries().len(),
            reviews,
            "the same turn, deduplicated by Conn"
        );
        let sent: Vec<_> = conn
            .received()
            .into_iter()
            .filter(|turn| turn["request_id"] == lost["request_id"])
            .collect();
        assert_eq!(sent.len(), 2, "the request was sent again with its ID");
        assert_eq!(sent[1]["target"], lost["target"]);
        assert_eq!(rows().await, 2, "a replay adds no row");
        assert_eq!(
            row(lost["request_id"].as_str().unwrap()).await.as_deref(),
            Some("codex-work/gpt-x/high/accepted")
        );
        assert_eq!(
            history(&agent(&s, &task, "reviewer").await),
            [sel("codex-work", "gpt-x", Some("high"))]
        );
    })
    .await;
}

/// A Conn Server's model or effort refusal stays a visible `turn_failed` with its own text: nothing is substituted, each
/// retry sends the selection chosen at that moment, and the launch selection follows the choice while no conversation
/// exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conn_server_refusal_stays_visible_with_no_fallback_and_a_new_choice_is_used() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        copy(project, task.as_i64().unwrap()).await;
        let x1 = sel("codex-work", "gpt-x", Some("high"));
        let x2 = sel("codex-work", "gpt-5.5", Some("ultra"));
        let x3 = sel("codex-work", "gpt-5.5", Some("low"));

        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        conn.refuse
            .lock()
            .unwrap()
            .push_back((rpc::TASK_MODEL_REFUSED, MODEL_TEXT));
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let shown = show(&s, &task).await;
        assert_eq!(shown["needs_attention"], true, "{shown}");
        assert_eq!(shown["attention"]["reason"], "turn_failed", "{shown}");
        assert_eq!(
            shown["attention"]["message"],
            format!("model_refused {MODEL_TEXT}"),
            "{shown}"
        );
        assert!(
            conn.deliveries().is_empty(),
            "no turn was accepted and none was substituted"
        );
        assert_eq!(conn.models(), std::slice::from_ref(&x1));
        let request = conn.received()[0]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            row_of(&task, "implementer", &request).await.as_deref(),
            Some("codex-work/gpt-x/high/refused")
        );

        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("ultra"), 1),
        )
        .await;
        crate::extensions::settle_background().await;
        conn.refuse
            .lock()
            .unwrap()
            .push_back((rpc::TASK_EFFORT_REFUSED, EFFORT_TEXT));
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let shown = show(&s, &task).await;
        assert_eq!(shown["attention"]["reason"], "turn_failed", "{shown}");
        assert_eq!(
            shown["attention"]["message"],
            format!("effort_refused {EFFORT_TEXT}"),
            "{shown}"
        );
        assert!(conn.deliveries().is_empty());
        assert_eq!(
            row_of(&task, "implementer", &request).await.as_deref(),
            Some("codex-work/gpt-5.5/ultra/refused"),
            "the refused row follows the new choice, on the same request ID"
        );

        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("low"), 2),
        )
        .await;
        crate::extensions::settle_background().await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(
            conn.models(),
            [x1, x2, x3.clone()],
            "every attempt carried the choice of that moment"
        );
        let shown = show(&s, &task).await;
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert_eq!(conn.last()["target"]["type"], "new");
        let launched = agent(&s, &task, "implementer").await;
        assert_eq!(
            launch(&launched),
            x3,
            "no conversation existed, so the launch selection follows the choice"
        );
        assert_eq!(
            conn.request_ids(),
            HashSet::from([request.clone()]),
            "every attempt kept the one request ID"
        );
        assert_eq!(conn.last()["request_id"], json!(request));
        assert_eq!(rows().await, 1, "and the one turn row");
        assert_eq!(
            row_of(&task, "implementer", &request).await.as_deref(),
            Some("codex-work/gpt-5.5/low/accepted")
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_family_refused_launch_replay_can_be_corrected_on_the_same_request() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Retry launch").await;
        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        conn.refuse.lock().unwrap().extend([
            ("conn.unavailable", "Conn is unreachable."),
            (rpc::TASK_MODEL_REFUSED, MODEL_TEXT),
        ]);
        started(&app, &s, project, &task).await;
        let first = conn.received().pop().unwrap();
        let request = first["request_id"].as_str().unwrap();
        assert_eq!(first["target"]["type"], "new");
        assert_eq!(
            row(request).await.as_deref(),
            Some("codex-work/gpt-x/high/pending")
        );

        // The launch never reached Conn. Its replay now positively refuses the frozen model.
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(conn.received(), [first.clone(), first.clone()]);
        assert!(conn.deliveries().is_empty());
        assert_eq!(
            row(request).await.as_deref(),
            Some("codex-work/gpt-x/high/refused")
        );

        set(
            &s,
            &task,
            "implementer",
            body("codex-work", "gpt-5.5", Some("low"), 1),
        )
        .await;
        crate::extensions::settle_background().await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(conn.request_ids(), HashSet::from([request.to_owned()]));
        assert_eq!(conn.deliveries().len(), 1);
        assert_eq!(
            conn.last()["target"]["model"],
            sel("codex-work", "gpt-5.5", Some("low"))
        );
        assert_eq!(
            row(request).await.as_deref(),
            Some("codex-work/gpt-5.5/low/accepted")
        );
        assert_eq!(rows().await, 1);
    })
    .await;
}

/// Refusals change nothing: unauthorized, unknown task, subtask, ended task, unknown role, unknown or malformed fields,
/// a missing or malformed `expected_revision`, and the switch. A task refused every time still starts with the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusals_change_nothing() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let valid = body("codex-work", "gpt-x", Some("high"), 0);

        let (status, reply) = put(&s, &json!(999_999), "implementer", valid.clone()).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::NOT_FOUND, "not_found"),
            "{reply}"
        );
        db::insert_node("outsider", "10.44.0.81", &[], Utc::now())
            .await
            .unwrap();
        db::access::set_address("outsider", Some("10.44.0.81"))
            .await
            .unwrap();
        let response = s
            .app
            .request(Method::PUT, format!("{T}/{task}/models/implementer"))
            .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 81))
            .json(valid.clone())
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let (status, reply) = put(&s, &task, "tester", valid.clone()).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{reply}"
        );
        let long = |n: usize| "a".repeat(n);
        let with = |key: &str, value: Value| {
            let mut changed = valid.clone();
            changed[key] = value;
            changed
        };
        let without = |key: &str| {
            let mut changed = valid.clone();
            changed.as_object_mut().unwrap().remove(key);
            changed
        };
        for bad in [
            json!([]),
            json!("codex-work"),
            with("options", json!({"effort": "high"})),
            without("expected_revision"),
            with("expected_revision", json!(-1)),
            with("expected_revision", json!("0")),
            with("expected_revision", json!(0.5)),
            without("provider_instance_id"),
            with("provider_instance_id", json!("")),
            with("provider_instance_id", json!("-codex")),
            with("provider_instance_id", json!("codex work")),
            with("provider_instance_id", json!(long(65))),
            with("provider_instance_id", json!(5)),
            without("model"),
            with("model", json!("")),
            with("model", json!("gpt x")),
            with("model", json!("gpt\u{7}x")),
            with("model", json!(long(256))),
            with("effort", json!("")),
            with("effort", json!("very high")),
            with("effort", json!(long(65))),
            with("effort", json!(3)),
        ] {
            let (status, reply) = put(&s, &task, "implementer", bad.clone()).await;
            assert_eq!(
                (status, code(&reply)),
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
                "{bad} {reply}"
            );
        }
        // The edge of every bound is accepted, and a null effort is the same as none.
        let edge = body(&long(64), &long(255), Some(&long(64)), 0);
        assert_eq!(set(&s, &task, "reviewer", edge).await["model"], long(255));
        let mut nulled = body("codex-work", "gpt-x", None, 1);
        nulled["effort"] = Value::Null;
        let nulled = set(&s, &task, "reviewer", nulled).await;
        assert_eq!(
            (nulled["revision"].clone(), nulled["effort"].clone()),
            (json!(2), Value::Null)
        );

        // A subtask has no agents of its own.
        let historical = super::backlog_task(&s, project).await;
        let slice = super::historical_child(&historical, 1).await;
        let (status, reply) = put(&s, &slice, "implementer", valid.clone()).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "tasks.subtask_lifecycle"),
            "{reply}"
        );

        // An ended task takes no change.
        let ended = todo(&s, project, "Ended").await;
        let (status, reply) = call(&s, Method::POST, &format!("{T}/{ended}/cancel"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        lifecycle_done(&app, &reply["data"], "tasks.cancel").await;
        super::task_settled(&app, &ended).await;
        let (status, reply) = put(&s, &ended, "implementer", valid.clone()).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "tasks.ended"),
            "{reply}"
        );

        // Nothing was saved for the task: it starts with the built-in default.
        started(&app, &s, project, &task).await;
        assert_eq!(conn.last()["target"]["model"], builtin("implementer"));

        db::extensions::set("tasks", false).await.unwrap();
        let (status, reply) = put(&s, &task, "implementer", valid).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "extension.disabled"),
            "{reply}"
        );
    })
    .await;
}

/// A body that still names a model policy is refused before the start clears or reserves anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_takes_no_model_policy() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        for policy in [
            json!({"allowed_models": ["claude-opus-5-5"]}),
            json!({"max_requests": 7}),
        ] {
            let (status, reply) = begin(&app, &s, &task, Some(policy)).await;
            assert_eq!(
                (status, code(&reply)),
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
                "{reply}"
            );
        }
        assert!(conn.received().is_empty());
        assert_eq!(show(&s, &task).await["status"], "todo");
        started(&app, &s, project, &task).await;
        assert_eq!(conn.last()["target"]["model"], builtin("implementer"));
    })
    .await;
}

/// How a relay request ends without Conn's answer reaching the Hub.
#[derive(Clone, Copy, Debug)]
enum Unacknowledged {
    /// Conn took the turn and the reply was lost.
    LostReply,
    /// Conn was unreachable and recorded nothing.
    TransportError,
}

/// An unacknowledged request replays its recorded selection exactly, even when the choice changed meanwhile: its row
/// stays the one that was sent, the new choice reaches the next turn only, as a `Configure` of the same thread.
async fn unacknowledged_request_replays_its_recorded_selection(how: Unacknowledged) {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let a = sel("codex-work", "gpt-x", Some("high"));
        let b = sel("codex-alt", "gpt-5.5", Some("low"));
        set(
            &s,
            &task,
            "reviewer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        let instance = started(&app, &s, project, &task).await;

        match how {
            Unacknowledged::LostReply => conn.lose.store(1, Ordering::SeqCst),
            Unacknowledged::TransportError => conn
                .refuse
                .lock()
                .unwrap()
                .push_back(("conn.unavailable", "Conn is unreachable.")),
        }
        deliver(&app, &conn, instance, C1).await;
        let shown = show(&s, &task).await;
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert!(shown["attention"].is_null(), "{shown}");
        assert_eq!(
            db::sql(
                "SELECT COUNT(*) FROM task_retries WHERE task_id = ?1 AND kind = 'turn_dispatch'"
            )
            .unwrap()
            .bind(task.as_i64().unwrap())
            .scalar::<i64>()
            .await
            .unwrap(),
            Some(1)
        );
        let sent = conn.received().pop().unwrap();
        assert_eq!(sent["target"]["model"], a, "{how:?}: {sent}");
        let request = sent["request_id"].as_str().unwrap().to_owned();
        let accepted = conn.deliveries().len();
        assert_eq!(
            row_of(&task, "reviewer", &request).await.as_deref(),
            Some("codex-work/gpt-x/high/pending"),
            "{how:?}: sent, outcome unknown"
        );

        // The user changes the choice before the replay: the unacknowledged request is not re-resolved.
        let changed = set(
            &s,
            &task,
            "reviewer",
            body("codex-alt", "gpt-5.5", Some("low"), 1),
        )
        .await;
        assert_eq!(changed["revision"], 2);
        assert_eq!(
            row_of(&task, "reviewer", &request).await.as_deref(),
            Some("codex-work/gpt-x/high/pending"),
            "{how:?}: a change never rewrites a sent row"
        );

        restart(&app).await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let replays: Vec<_> = conn
            .received()
            .into_iter()
            .filter(|turn| turn["request_id"] == json!(request))
            .collect();
        assert_eq!(replays.len(), 2, "{how:?}: the request was sent again");
        assert_eq!(
            replays[1]["target"], sent["target"],
            "{how:?}: the replay is exactly what was sent, choice A"
        );
        let expected = accepted + usize::from(matches!(how, Unacknowledged::TransportError));
        assert_eq!(conn.deliveries().len(), expected, "{how:?}");
        assert_eq!(
            row_of(&task, "reviewer", &request).await.as_deref(),
            Some("codex-work/gpt-x/high/accepted"),
            "{how:?}: the row stays A and is accepted"
        );
        assert_eq!(rows().await, 2, "{how:?}: a replay adds no row");
        let reviewer = agent(&s, &task, "reviewer").await;
        assert_eq!(history(&reviewer), std::slice::from_ref(&a));
        assert_eq!(states(&reviewer), ["accepted"]);

        // The new choice reaches the next reviewer turn only, in a fresh conversation.
        let first = conn.last();
        assert_eq!(first["request_id"], json!(request));
        let thread = conn.thread(&first);
        conn.finish(instance, &first, rejection(C1)).await;
        assert_eq!(conn.last()["target"]["type"], "existing");
        assert_eq!(
            deliver(&app, &conn, instance, C2).await.status,
            db::Status::Succeeded
        );
        let next = conn.last();
        assert_eq!(next["target"]["type"], "new", "{how:?}: {next}");
        assert_ne!(conn.thread(&next), thread);
        assert_eq!(next["target"]["model"], b, "{how:?}: {next}");
        let reviewer = agent(&s, &task, "reviewer").await;
        assert_eq!(history(&reviewer), [a, b]);
        assert_eq!(states(&reviewer), ["accepted", "accepted"]);
    })
    .await;
}

/// A reply lost after Conn took the turn: the choice changed from A to B before the replay, which still sends A and
/// keeps its row A; B applies from the next turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_reply_replays_the_selection_that_was_sent_not_the_new_choice() {
    unacknowledged_request_replays_its_recorded_selection(Unacknowledged::LostReply).await;
}

/// A transport error with no word from Conn: the outcome is unknown, so the replay still sends A.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transport_error_replays_the_selection_that_was_sent_not_the_new_choice() {
    unacknowledged_request_replays_its_recorded_selection(Unacknowledged::TransportError).await;
}

/// Two tasks reuse one request UUID (a client may send the same ID to any task): each agent keeps its own row,
/// selection and acceptance, the second task's turn is not suppressed, and the first task's model does not leak.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_tasks_reusing_one_request_id_keep_their_own_rows_selections_and_acceptance() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let a_choice = sel("codex-work", "gpt-x", Some("high"));
        let b_choice = sel("codex-alt", "gpt-5.5", Some("low"));

        let first = todo(&s, project, "First").await;
        set(
            &s,
            &first,
            "implementer",
            body("codex-work", "gpt-x", Some("high"), 0),
        )
        .await;
        started(&app, &s, project, &first).await;
        let shared = conn.last()["request_id"].as_str().unwrap().to_owned();
        assert_eq!(conn.last()["target"]["model"], a_choice);
        assert_eq!(
            row_of(&first, "implementer", &shared).await.as_deref(),
            Some("codex-work/gpt-x/high/accepted")
        );

        // The second task's first request goes unanswered (pending); the client then reuses the first task's ID.
        let second = todo(&s, project, "Second").await;
        set(
            &s,
            &second,
            "implementer",
            body("codex-alt", "gpt-5.5", Some("low"), 0),
        )
        .await;
        let instance = copy(project, second.as_i64().unwrap()).await;
        conn.refuse
            .lock()
            .unwrap()
            .push_back(("conn.unavailable", "Conn is unreachable."));
        let (status, reply) = begin(&app, &s, &second, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let own = conn.received().pop().unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(own, shared);
        assert_eq!(
            row_of(&second, "implementer", &own).await.as_deref(),
            Some("codex-alt/gpt-5.5/low/pending")
        );
        db::sql("UPDATE task_agent_turns SET request_id = ?2 WHERE request_id = ?1")
            .unwrap()
            .bind(own.clone())
            .bind(shared.clone())
            .statement()
            .await
            .unwrap();
        db::sql("UPDATE task_workflows SET state = REPLACE(state, ?2, ?3) WHERE task_id = ?1")
            .unwrap()
            .bind(second.as_i64().unwrap())
            .bind(own.clone())
            .bind(shared.clone())
            .statement()
            .await
            .unwrap();

        restart(&app).await;
        let (status, reply) = begin(&app, &s, &second, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let delivered = conn.last();
        assert_eq!(
            conn.deliveries().len(),
            2,
            "the second task's turn is not suppressed by the first task's request"
        );
        assert_eq!(delivered["request_id"], json!(shared));
        assert_eq!(delivered["instance_id"], json!(instance));
        assert_eq!(
            delivered["target"]["model"], b_choice,
            "the first task's model does not leak"
        );

        assert_eq!(
            row_of(&first, "implementer", &shared).await.as_deref(),
            Some("codex-work/gpt-x/high/accepted")
        );
        assert_eq!(
            row_of(&second, "implementer", &shared).await.as_deref(),
            Some("codex-alt/gpt-5.5/low/accepted")
        );
        assert_eq!(rows().await, 2);
        let first = agent(&s, &first, "implementer").await;
        let second = agent(&s, &second, "implementer").await;
        assert_eq!(history(&first), [a_choice]);
        assert_eq!(history(&second), [b_choice]);
        assert_eq!(states(&first), ["accepted"]);
        assert_eq!(states(&second), ["accepted"]);
    })
    .await;
}

/// Boots the live NATS server and the Hub on it.
async fn live(conn: &Arc<FakeConn>) -> (crate::nats_auth::tests::Live, Application) {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let app = app_on(Arc::clone(conn), Some(live.hub.clone()));
    (live, app)
}

async fn live_hub(app: &Application) -> (TestState, i64) {
    let (s, project) = hub(app).await;
    s.bus.setup().await.unwrap();
    (s, project)
}

const PROJECT: &str = "/api/v1/projects/shop";

/// A Project `task_models` update that must succeed.
async fn project_models(s: &TestState, models: Value) {
    let (status, reply) = call(
        s,
        Method::PATCH,
        PROJECT,
        Some(json!({"task_models": models})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

fn chosen(instance: &str, model: &str, effort: &str) -> Value {
    json!({"provider_instance_id": instance, "model": model, "effort": effort})
}

/// An earlier Hub started the task with one allowed model. A task's own choice and a Project default outside it are saved
/// and dispatched all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_earlier_hubs_guard_limits_neither_an_edit_nor_a_dispatch() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Fix").await;
        let instance = started(&app, &s, project, &task).await;
        for (statement, id) in [
            (
                "INSERT INTO ai_router_guarded_instances (instance_id) VALUES (?1)",
                i64::try_from(instance).unwrap(),
            ),
            (
                r#"UPDATE task_instances SET applied_policy = '{"allowed_models":["claude-opus-5-5"],"max_requests":0}'
                   WHERE task_id = ?1"#,
                task.as_i64().unwrap(),
            ),
        ] {
            db::sql(statement).unwrap().bind(id).statement().await.unwrap();
        }

        set(&s, &task, "reviewer", body("codex-work", "gpt-x", Some("high"), 0)).await;
        project_models(
            &s,
            json!({"implementer": chosen("codex-work", "gpt-5.5", "low")}),
        )
        .await;
        assert_eq!(
            deliver(&app, &conn, instance, C1).await.status,
            db::Status::Succeeded
        );
        assert_eq!(
            conn.last()["target"]["model"],
            sel("codex-work", "gpt-x", Some("high"))
        );
        conn.finish(instance, &conn.last(), rejection(C1)).await;
        assert_eq!(
            conn.last()["target"]["model"],
            sel("codex-work", "gpt-5.5", Some("low"))
        );
        assert_eq!(show(&s, &task).await["needs_attention"], false);
    })
    .await;
}

const HUB_MODELS: &str = "/api/v1/task-models";

#[laravel::test(app = crate::app::testing_mcp)]
async fn hub_task_models_patch_is_atomic_and_requires_tasks(app: Application) {
    let (s, _) = ready(&app).await;
    for method in [Method::GET, Method::PATCH] {
        let response = s
            .app
            .request(method, HUB_MODELS)
            .with_ip(std::net::Ipv4Addr::new(10, 44, 0, 250))
            .json(json!({}))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
    let (status, initial) = call(&s, Method::GET, HUB_MODELS, None).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    for (role, effort) in [("implementer", "medium"), ("reviewer", "high")] {
        assert_eq!(
            initial["data"][role],
            json!({
                "provider_instance_id":"claudeAgent","model":"claude-opus-5-5","effort":effort,"source":"default"
            })
        );
    }
    let choice = json!({"provider_instance_id":"codex","model":"gpt-6.3-astra"});
    let (status, saved) = call(
        &s,
        Method::PATCH,
        HUB_MODELS,
        Some(json!({"implementer":choice})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["data"]["implementer"],
        json!({
            "provider_instance_id":"codex","model":"gpt-6.3-astra","effort":null,"source":"hub"
        })
    );
    assert_eq!(saved["data"]["reviewer"], initial["data"]["reviewer"]);
    for invalid in [
        Value::Null,
        json!([]),
        json!(false),
        json!("invalid"),
        json!({"implementer":null,"other":choice}),
        json!({"implementer":null,"reviewer":{"provider_instance_id":"codex","model":"m","extra":1}}),
        json!({"implementer":null,"reviewer":{"provider_instance_id":"codex","model":"bad model"}}),
        json!({"implementer":null,"reviewer":42}),
        json!({"implementer":null,"reviewer":{}}),
    ] {
        let (status, reply) = call(&s, Method::PATCH, HUB_MODELS, Some(invalid)).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed"),
            "{reply}"
        );
        assert_eq!(call(&s, Method::GET, HUB_MODELS, None).await.1, saved);
    }
    let (status, cleared) = call(
        &s,
        Method::PATCH,
        HUB_MODELS,
        Some(json!({"implementer":null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared, initial);
    let (updated, error) =
        super::tool(&s, "task-models-update", json!({"implementer": choice})).await;
    assert!(!error, "{updated}");
    assert_eq!(updated, saved);
    let (shown, error) = super::tool(&s, "task-models-show", json!({})).await;
    assert!(!error, "{shown}");
    assert_eq!(shown, saved);

    db::extensions::set("tasks", false).await.unwrap();
    for (method, body) in [(Method::GET, None), (Method::PATCH, Some(json!({})))] {
        let (status, reply) = call(&s, method, HUB_MODELS, body).await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::CONFLICT, "extension.disabled"),
            "{reply}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hub_task_models_project_null_restores_inheritance() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let path = "/api/v1/projects/shop";
        let hub = json!({"provider_instance_id":"codex","model":"gpt-6.3-astra","effort":"high"});
        let (status, reply) = call(
            &s,
            Method::PATCH,
            HUB_MODELS,
            Some(json!({"implementer":hub,"reviewer":hub})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        let local = json!({"provider_instance_id":"custom","model":"local","effort":null});
        for (patch, implementer, reviewer) in [
            (
                json!({"implementer":local,"reviewer":local}),
                "project",
                "project",
            ),
            (json!({"implementer":null}), "default", "project"),
            (Value::Null, "default", "default"),
        ] {
            let (status, reply) =
                call(&s, Method::PATCH, path, Some(json!({"task_models":patch}))).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            let (status, reply) = call(&s, Method::GET, path, None).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
            for (role, source) in [("implementer", implementer), ("reviewer", reviewer)] {
                let mut expected = if source == "project" {
                    local.clone()
                } else {
                    hub.clone()
                };
                expected["source"] = json!(source);
                assert_eq!(reply["data"]["task_models"][role], expected);
            }
        }
        let task = todo(&s, project, "Inherited").await;
        started(&app, &s, project, &task).await;
        assert_eq!(
            conn.last()["target"]["model"],
            sel("codex", "gpt-6.3-astra", Some("high"))
        );
    })
    .await;
}

#[tokio::test]
async fn task_family_settings_validate_keys_without_freezing_a_release() {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = todo(&s, project, "Family validation").await;
        for (provider, model) in [
            ("codex", "unknown"),
            ("claudeAgent", "astra"),
            ("codex", "opus"),
            ("custom", "neon"),
        ] {
            let (status, reply) =
                put(&s, &task, "implementer", body(provider, model, None, 0)).await;
            assert_eq!(
                (status, code(&reply)),
                (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
            );
        }
        let (status, reply) = call(
            &s,
            Method::PATCH,
            PROJECT,
            Some(json!({"task_models":{
                "reviewer":chosen("antigravity", "astra", "high")
            }})),
        )
        .await;
        assert_eq!(
            (status, code(&reply)),
            (StatusCode::UNPROCESSABLE_ENTITY, "validation_failed")
        );
        assert_eq!(overrides(&task).await, 0);
        let saved = set(
            &s,
            &task,
            "implementer",
            body("codex", "astra", Some("high"), 0),
        )
        .await;
        assert_eq!(saved["model"], "astra");
        assert_eq!(saved["source"], "task");
        // Without a catalog the family names no model, so a start stops before it makes a copy.
        let other = todo(&s, project, "Unresolved family").await;
        set(&s, &other, "implementer", body("codex", "astra", None, 0)).await;
        let (status, reply) = call(&s, Method::POST, &format!("{T}/{other}/start"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let failed = lifecycle_done(&app, &reply["data"], "tasks.provision").await;
        assert!(failed.error.unwrap().contains("catalog"));
        assert_eq!(conn.received(), Vec::<Value>::new());

        set(
            &s,
            &task,
            "implementer",
            body("claudeAgent", "claude-opus-5-5[1m]", Some("high"), 1),
        )
        .await;
        started(&app, &s, project, &task).await;
        assert_eq!(
            conn.last()["target"]["model"],
            sel("claudeAgent", "claude-opus-5-5[1m]", Some("high"))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn task_family_live_nats_models_follow_the_catalog_and_a_frozen_request_does_not() {
    let conn = Arc::new(FakeConn::default());
    let (_live, app) = live(&conn).await;
    app.scope(async || {
        let (s, project) = live_hub(&app).await;
        db::sql(
            "INSERT INTO ai_router_setups (id, router_url, management_key, created_at, updated_at)
             VALUES (1, 'http://127.0.0.1:9', 'fixture', '', '')",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        let publish = async |release: &str| {
            let snapshot = json!({
                "collected_at":"2026-12-22T00:00:00Z", "accounts":[], "providers":[],
                "models":[{"provider":"codex","id":release},{"provider":"claude","id":"claude-opus-5-5"}],
                "offered":{"codex":[release],"claude":["claude-opus-5-5"]}
            });
            db::sql(
                "INSERT INTO ai_router_snapshots (id, payload, taken_over_at) VALUES (1, ?1, '')
                 ON CONFLICT (id) DO UPDATE SET payload = excluded.payload, version = version + 1",
            )
            .unwrap()
            .bind(snapshot.to_string())
            .statement()
            .await
            .unwrap();
        };
        publish("gpt-6.3-astra").await;
        project_models(&s, json!({"implementer": chosen("codex", "astra", "high")})).await;
        let task = todo(&s, project, "Family models").await;
        set(&s, &task, "reviewer", body("claudeAgent", "opus", None, 0)).await;
        let instance = copy(project, task.as_i64().unwrap()).await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let initial = ["gpt-6.3-astra", "claude-opus-5-5"];
        let launch = sel("codex", initial[0], Some("high"));
        assert_eq!(conn.last()["target"]["model"], launch);

        // The accepted implementer is still calling 6.3. A start after the promotion sends nothing again.
        publish("gpt-6.10-astra").await;
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(conn.received().len(), 1);
        assert_eq!(deliver(&app, &conn, instance, C1).await.status, db::Status::Succeeded);
        assert_eq!(conn.last()["target"]["model"], sel("claudeAgent", initial[1], None));

        // Conn accepted Configure and the send, but the reply never reached Hub.
        conn.lose.store(1, Ordering::SeqCst);
        conn.finish(instance, &conn.last(), rejection(C1)).await;
        let next = conn.last();
        assert_eq!(next["target"]["type"], "configure");
        assert_eq!(next["target"]["model"], sel("codex", "gpt-6.10-astra", Some("high")));
        let request = next["request_id"].as_str().unwrap();
        let pending = "codex/gpt-6.10-astra/high/pending";
        assert_eq!(row(request).await.as_deref(), Some(pending));

        // A changed listing can refuse Configure before the send checks the
        // request ID. Neither refusal establishes what happened on the first send.
        publish("gpt-6.11-astra").await;
        for refusal in [rpc::TASK_MODEL_REFUSED, rpc::TASK_EFFORT_REFUSED] {
            let before = conn.received().len();
            conn.refuse.lock().unwrap().push_back((refusal, "No longer listed."));
            let (status, reply) = begin(&app, &s, &task, None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            assert_eq!(conn.received().len(), before + 1);
            assert_eq!(conn.received().last(), Some(&next));
            assert_eq!(row(request).await.as_deref(), Some(pending));
        }
        let (status, reply) = begin(&app, &s, &task, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(conn.received().last(), Some(&next));
        assert_eq!(conn.deliveries().len(), 3);
        assert_eq!(row(request).await.as_deref(), Some("codex/gpt-6.10-astra/high/accepted"));
        assert_eq!(
            history(&agent(&s, &task, "implementer").await),
            [launch, next["target"]["model"].clone()]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objective_check_operation_and_evidence_agree_after_reload() {
    objective_checks(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn objective_check_with_a_project_command_keeps_its_pass_after_reload() {
    objective_checks(Some("make check")).await;
}

/// A failing and a clean check of an objective command, in a Project with the check command `project_check`.
async fn objective_checks(project_check: Option<&str>) {
    let conn = Arc::new(FakeConn::default());
    let app = app(Arc::clone(&conn));
    app.scope(async || {
        let (s, project) = hub(&app).await;
        let task = super::create_unqueued(&s, json!({
            "project_id":project,"title":"Fix API","brief":READY,"status":"todo",
            "objectives":[{"id":"api","position":1,"title":"Fixed","verify_command":"test -f fixed","directory":"app"}]
        })).await["id"].clone();
        let set_check = async |command: Option<&str>| {
            let change = json!({"task_check": command});
            let (status, reply) = call(&s, Method::PATCH, "/api/v1/projects/shop", Some(change)).await;
            assert_eq!(status, StatusCode::OK, "{reply}");
        };
        set_check(project_check).await;
        let instance = started(&app, &s, project, &task).await;
        let clean = if project_check.is_some() {("passed", json!(0))} else {("unconfigured", Value::Null)};
        for (index, commit, (status, code), item_code, operation_status) in [
            (0, C1, ("failed", json!(7)), 7, db::Status::Failed),
            (1, C2, clean, 0, db::Status::Succeeded),
        ] {
            let mut receipt = delivery(commit);
            receipt["objective_evidence"] = json!([{"id":"api","evidence":"Inspected file"}]);
            conn.finish(instance, &conn.last(), receipt).await;
            let id = last_check().await;
            settle_check(&app, id).await;
            restart(&app).await;
            let operation = db::get_operation(id).await.unwrap().unwrap();
            assert_eq!(operation.status, operation_status);
            let summary = operation.result.unwrap();
            let shown = show(&s, &task).await;
            let checks = &shown["evidence"]["checks"];
            assert_eq!(checks.as_array().unwrap().len(), index + 1);
            let check = &checks[index];
            assert_eq!(check["operation_id"],id.to_string());
            assert_eq!(check["kind"],"command");
            for result in [&summary,check] {
                assert_eq!(result["commit"],commit);
                assert_eq!(result["status"],status);
                assert_eq!(result["exit_code"],code);
                assert!(!result.to_string().contains("synthetic-private-value"));
                assert!(!result.to_string().contains("raw project log"));
            }
            assert_eq!(check["objective_results"], summary["objective_results"]);
            let item = &check["objective_results"][0];
            assert_eq!(item["id"],"api");
            assert_eq!(item["status"],if item_code == 0 {"passed"} else {"failed"});
            assert_eq!(item["exit_code"],item_code);
            assert_eq!(item["seconds"],0.25);
            let tail = item["output"].as_str().unwrap();
            assert!(tail.len() <= orbit_proto::instance_check::OBJECTIVE_OUTPUT_BYTES);
            assert!(tail.contains("[REDACTED]") && tail.ends_with("checked"));
            let reported = item_code == 0 && project_check.is_some();
            assert_eq!(check["report"].is_object(), reported);
            assert_eq!(summary.get("steps").is_some(), reported);
            let warned = check["summary"].as_str().unwrap().starts_with("Warning — No Project check configured.");
            assert_eq!(warned, status == "unconfigured");
        }
        // The command ordered for the check decides: a later setting rewrites no result.
        let before = show(&s, &task).await["evidence"]["checks"].clone();
        set_check(if project_check.is_some() {None} else {Some("make check")}).await;
        assert_eq!(show(&s, &task).await["evidence"]["checks"], before);
    }).await;
}

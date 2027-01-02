//! Interactive macOS tasks (`mode: interactive`, `task:turn`, `task:finish`):
//! - opt-in mode with mandatory macOS runner (no silent Linux fallback), offline refusal and VM queue admission;
//! - end-to-end isolated Hub HTTP + MCP (`/mcp`) + real `orbit_agent::conn_relay::Relay` sidecar at `/srv/workspace`;
//! - incremental user-directed edits on the same guest and Conn thread with no early check, review, publish or cleanup;
//! - busy/unanswered/failed/missing-candidate refusals, duplicate/restarted start and Finish recovery;
//! - cancellation cleanup (VM destroy + slot release) and automated old-path regression.

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use chrono::Utc;
use laravel::Application;
use orbit_agent::conn_relay::{Access, Instances, Relay, Session};
use orbit_proto::{
    action,
    conn::{Event, Observation, ReceiptFile},
    instance::INSTANCE_VM_LIMIT_REACHED,
    rpc::{self, TaskTurn},
};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::runner::{
    MAC, branch_from_main, count, created, creates, node, runner, set_project_runner, start, todo,
    vm_made,
};
use super::{
    READY, T, code, command, create, last_check, lifecycle_done, ready, reserved, settle_check,
    show, tool,
};
use crate::api::tests::{HubRequests as _, TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db;

const TEMPLATE: &str = "nick-vm";
pub(super) const COMMIT_1: &str = "1111111111111111111111111111111111111111";
const COMMIT_2: &str = "2222222222222222222222222222222222222222";

#[derive(Default)]
struct ConnMcpState {
    launches: AtomicUsize,
    launched_by_request: Mutex<HashMap<String, String>>,
    sends: Mutex<Vec<(String, String, String)>>,
    by_request: Mutex<HashMap<String, (String, String)>>,
    /// Number of upcoming `conn_thread_send` replies to fail (HTTP 504) AFTER Conn has already
    /// accepted and recorded the run, modelling a slow/dropped ack across relay or network.
    drop_send_replies: AtomicUsize,
    /// Tool results with which the next `conn_thread_launch` calls refuse, before any thread exists.
    refuse_launches: Mutex<VecDeque<Value>>,
    /// Tool results with which the next `conn_thread_send` calls refuse, before Conn accepts a run.
    refuse_sends: Mutex<VecDeque<Value>>,
}

struct LocalConn(String);

impl Instances for LocalConn {
    async fn sync_home_files(
        &self,
        _: u64,
        _: Vec<orbit_proto::instance::AgentHomeFile>,
        _: std::time::Instant,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn session(&self, id: u64, _access: Access) -> Result<Session, String> {
        Ok(Session::new(
            self.0.clone(),
            Zeroizing::new(format!("prompt-{id}")),
        ))
    }

    async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        ReceiptFile::Missing
    }
}

async fn conn_mcp_handler(
    State(state): State<Arc<ConnMcpState>>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Bearer prompt-")
    );
    if input["method"] == "initialize" {
        return Response::builder()
            .header("mcp-session-id", "interactive-session")
            .body(Body::empty())
            .unwrap();
    }
    assert_eq!(headers["mcp-session-id"], "interactive-session");
    if input["method"] == "notifications/initialized" {
        return Response::builder().status(202).body(Body::empty()).unwrap();
    }
    let params = &input["params"];
    let result = match params["name"].as_str().unwrap() {
        "conn_thread_launch" | "orbit_review_launch" => {
            // The relay launches on the task checkout itself, under Conn Server's id for its root and with no
            // Conn Server project row; an MCP client outside a Conn thread must name a project.
            assert_eq!(params["arguments"]["projectId"], "project:697001a97dde0d09");
            assert_eq!(
                params["arguments"]["workspaceStrategy"],
                json!({"type": "existing_folder", "folderPath": "/srv/workspace"})
            );
            if let Some(refused) = state.refuse_launches.lock().unwrap().pop_front() {
                return Json(json!({"jsonrpc": "2.0", "id": 1, "result": refused})).into_response();
            }
            let req_id = params["arguments"]["clientRequestId"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut launched = state.launched_by_request.lock().unwrap();
            let thread_id = if let Some(existing) = launched.get(&req_id) {
                existing.clone()
            } else {
                let n = state.launches.fetch_add(1, Ordering::SeqCst) + 1;
                let id = if params["name"] == "orbit_review_launch" {
                    format!("mcp:review:thread-{n}")
                } else {
                    format!("thread-{n}")
                };
                launched.insert(req_id, id.clone());
                id
            };
            json!({"threadId": thread_id, "runId": null,
                "modelSelection": conn_server_selection(&params["arguments"]["modelSelection"])})
        }
        "orbit_review_ready" => json!({"readOnly":true,"threadId":params["arguments"]["threadId"]}),
        "conn_thread_send" | "orbit_review_send" => {
            if let Some(refused) = state.refuse_sends.lock().unwrap().pop_front() {
                return Json(json!({"jsonrpc": "2.0", "id": 1, "result": refused})).into_response();
            }
            let args = &params["arguments"];
            let thread_id = args["threadId"].as_str().unwrap().to_owned();
            let message = args["message"].as_str().unwrap().to_owned();
            let req_id = args["clientRequestId"].as_str().unwrap().to_owned();
            let mut by_req = state.by_request.lock().unwrap();
            let reply = if let Some((existing_thread, existing_run)) = by_req.get(&req_id) {
                json!({"threadId": existing_thread, "runId": existing_run, "status": "queued"})
            } else {
                let run_id = format!("run:{thread_id}:{req_id}");
                by_req.insert(req_id, (thread_id.clone(), run_id.clone()));
                state
                    .sends
                    .lock()
                    .unwrap()
                    .push((thread_id.clone(), run_id.clone(), message));
                json!({"threadId": thread_id, "runId": run_id, "status": "queued"})
            };
            drop(by_req);
            if state
                .drop_send_replies
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Response::builder()
                    .status(StatusCode::GATEWAY_TIMEOUT)
                    .body(Body::empty())
                    .unwrap();
            }
            reply
        }
        other => panic!("unexpected Conn MCP tool {other}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "structuredContent": result}}))
        .into_response()
}

/// The selection a current Conn Server saves for a launch: the neutral `effort` becomes its driver's option.
pub(super) fn conn_server_selection(sent: &Value) -> Value {
    let mut saved =
        json!({"instanceId": sent["instanceId"], "model": sent["model"], "options": []});
    if let Some(effort) = sent["effort"].as_str() {
        saved["options"] = json!([{"id": "effort", "value": effort}]);
    }
    saved
}

pub(super) fn queue_app() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_CREATE => Ok(vm_made(params)),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

pub(super) async fn seed_mac_task_instance(project: i64, task_id: i64, name: &str) -> i64 {
    seed_task_instance(MAC, project, task_id, name).await
}

async fn seed_task_instance(host: &str, project: i64, task_id: i64, name: &str) -> i64 {
    let now = Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: host.into(),
            worker_node: None,
            name: name.into(),
            branch: Some(name.into()),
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
    db::instances::set_vm_template(instance.id, TEMPLATE)
        .await
        .unwrap();
    db::conn::reserve(instance.id, host, "10.44.0.20", (3800, 3899), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    db::sql(
        "INSERT INTO task_instances (task_id, name, instance_id, host, queued_at, slot_taken_at)
         VALUES (?1, ?2, ?3, (SELECT id FROM nodes WHERE name = ?4), ?5, ?5)",
    )
    .unwrap()
    .bind(task_id)
    .bind(name)
    .bind(instance.id)
    .bind(host)
    .bind(now.to_rfc3339())
    .statement()
    .await
    .unwrap();
    instance.id
}

fn delivery_receipt(commit: &str) -> ReceiptFile {
    ReceiptFile::Present(
        json!({
            "candidate_commit": commit,
            "check_results": [{"command": "cargo test", "status": "passed"}],
            "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verification_summary": "Targeted checks passed.",
        })
        .to_string(),
    )
}

fn approval_receipt(commit: &str) -> ReceiptFile {
    ReceiptFile::Present(
        json!({
            "objective_evidence":[{"id":"tests","evidence":"Verified tests"}],"verdict": "approved",
            "commit": commit,
            "blocking_findings": [],
            "title": "Interactive macOS change",
            "body": "Reviewed interactive edits.",
        })
        .to_string(),
    )
}

async fn observe(instance_id: u64, event_id: &str, thread_id: &str, event: Event) {
    observe_on(MAC, instance_id, event_id, thread_id, event).await;
}

async fn observe_on(node: &str, instance_id: u64, event_id: &str, thread_id: &str, event: Event) {
    let observation = Observation {
        instance_id,
        event_id: event_id.into(),
        thread_id: thread_id.into(),
        project_id: "proj-ws".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    };
    crate::conn_relay::observed(node, &observation)
        .await
        .unwrap();
}

/// `run` ends on `thread_id` with `receipt`: `turn_finished`, then `work_settled`.
async fn finish(
    instance_id: u64,
    event_id: &str,
    thread_id: &str,
    run: String,
    receipt: ReceiptFile,
) {
    finish_on(MAC, instance_id, event_id, thread_id, run, receipt).await;
}

/// [`finish`] on `node`'s Instance.
async fn finish_on(
    node: &str,
    instance_id: u64,
    event_id: &str,
    thread_id: &str,
    run: String,
    receipt: ReceiptFile,
) {
    let envelope = Observation {
        instance_id,
        event_id: event_id.into(),
        thread_id: thread_id.into(),
        project_id: "proj-ws".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: Event::TurnFinished {
            run_id: run.clone(),
        },
    };
    // The fake Conn Server names each run `run:<thread>:<request ID>`; the request ID is the turn's handoff ID.
    let handoff = run.rsplit(':').next().unwrap();
    crate::api::tests::finish_handoff(node, &envelope, &run, handoff, receipt).await;
}

async fn ensure_interactive_owner_env() {
    let now = Utc::now();
    db::insert_node("interactive-owner", "10.44.0.99", &[], now)
        .await
        .unwrap();
    db::conn::upsert_node_env(
        "interactive-owner",
        "env-interactive",
        "interactive-owner",
        "https://interactive-owner.test",
        "session",
        None,
        None,
        now,
    )
    .await
    .unwrap();
}

async fn interactive_todo(s: &TestState, project: i64, extra: Value) -> Value {
    ensure_interactive_owner_env().await;
    let mut body = json!({
        "project_id": project,
        "title": "Interactive desktop tweak",
        "status": "todo",
        "mode": "manual",
        "brief": READY,
        "objectives":command(),
        "owner": {
            "environment_id": "env-interactive",
            "thread_id": format!("thread-interactive-{}", Uuid::new_v4()),
        },
    });
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let task = super::create_unqueued(s, body).await;
    edit_loop(task["id"].as_i64().unwrap()).await;
    task
}

/// Makes `task` one an annotation batch created: only such a task edits in turns of its own until `task:finish`.
async fn edit_loop(task: i64) {
    db::sql(
        "INSERT INTO task_annotation_batches (project_id, kind, batch_id, task_id, annotations_sha256, route, received_at)
         SELECT project_id, 'annotator', 'batch-of-' || id, id, '', 'created', created_at FROM tasks WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .statement()
    .await
    .unwrap();
}

/// Interactive tasks opt in explicitly, refuse without a macOS runner (no silent Linux fallback), refuse an offline
/// macOS node without reserving, queue FIFO behind the host VM cap, and clone `nick-vm` once a slot frees.
#[laravel::test(app = queue_app)]
async fn interactive_mac_task_requires_macos_runner_handles_offline_and_vm_queue_without_linux_fallback(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", false).await;

    // Interactive tasks refuse subtasks on create.
    let (status, body) = create(
        &s,
        json!({
            "project_id": project,
            "title": "Bad interactive",
            "mode": "manual",
            "brief": READY,
            "subtasks": [
                {"title": "A", "brief": "**Slice:** A", "objectives":command()},
                {"title": "B", "brief": "**Slice:** B", "objectives":command()},
            ],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A web Project's task without a macOS runner would start on a Linux copy (see the web tests below); with the
    // Project's runner set, it always starts on that runner and never falls back to Linux.
    let no_runner = interactive_todo(&s, project, json!({})).await;
    assert_eq!(no_runner["mode"], "manual");
    assert_eq!(no_runner["interactive"]["phase"], "pending");

    // Offline Mac node refuses 503 node.unavailable without reserving.
    let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = start(&s, &no_runner).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(code(&body), "node.unavailable");
    assert_eq!(reserved(&no_runner["id"]).await, None);

    // Bring nick online at cap 1 with an existing VM holding the slot; interactive start queues FIFO.
    crate::presence::test_seen(MAC, "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/nodes/{MAC}/settings"),
        Some(json!({"max_concurrent_vms": 1})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let holder = todo(&s, project, json!({})).await;
    let holder_instance =
        seed_mac_task_instance(project, holder["id"].as_i64().unwrap(), "task-holder").await;
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
    )
    .unwrap()
    .bind(holder["id"].as_i64().unwrap())
    .statement()
    .await
    .unwrap();

    let (status, first_start) = start(&s, &no_runner).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first_start}");
    let done = lifecycle_done(&app, &first_start["data"], "tasks.provision").await;
    super::task_settled(&app, &no_runner["id"]).await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Succeeded);
    let shown = show(&s, &no_runner["id"]).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["start_waiting"]["code"], INSTANCE_VM_LIMIT_REACHED);
    assert_eq!(shown["start_waiting"]["position"], 1);
    assert!(creates(&s).is_empty());

    // Duplicate start while queued keeps the same place and clones nothing.
    let (status, dup_start) = start(&s, &no_runner).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{dup_start}");
    lifecycle_done(&app, &dup_start["data"], "tasks.provision").await;
    assert_eq!(
        show(&s, &no_runner["id"]).await["start_waiting"]["position"],
        1
    );
    assert!(creates(&s).is_empty());

    // Cancelling the slot holder destroys its VM, frees the slot, and wakes the interactive task on `nick-vm`.
    let (status, cancel_body) = call(
        &s,
        Method::POST,
        &format!("{T}/{}/cancel", holder["id"]),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{cancel_body}");
    lifecycle_done(&app, &cancel_body["data"], "tasks.cancel").await;
    crate::extensions::settle_background().await;
    created(&s, 1).await;
    let orders = creates(&s);
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].node, MAC);
    assert_eq!(orders[0].params["vm_template"], json!({"name": TEMPLATE}));
    assert!(orders[0].params.get("source").is_none());
    let destroyed =
        s.bus.agent().unwrap().runs().into_iter().any(|r| {
            r.kind == action::INSTANCE_DESTROY && r.params["instance_id"] == holder_instance
        });
    assert!(destroyed, "cancelling the holder destroyed its VM");
}

/// Full isolated Hub HTTP + MCP (`/mcp`) + real `orbit_agent::conn_relay::Relay` sidecar test:
/// incremental edits on the same guest/thread, no early check/review/publish, active turn and question rejection,
/// duplicate/restarted start & Finish, explicit Finish -> guarded check -> independent Reviewer -> waiting_for_review,
/// and automated old-path regression.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_mac_task_end_to_end_incremental_edits_mcp_conn_relay_and_explicit_finish() {
    let conn_state = Arc::new(ConnMcpState::default());
    let router = Router::new()
        .route("/mcp", post(conn_mcp_handler))
        .with_state(Arc::clone(&conn_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();
    let relay_for_agent = Arc::clone(&relay);
    let app = crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay_for_agent);
        let rt = runtime.clone();
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(|e| orbit_proto::ActionError::coded("conn.unavailable", e))?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "all checks green")),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // 1. MCP tools/list exposes task-turn and task-finish when tasks is enabled.
        let list_res = s
            .app
            .request(Method::POST, "/mcp")
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
            .await;
        assert_eq!(list_res.status(), StatusCode::OK);
        let tools_reply: Value = serde_json::from_str(&list_res.text()).unwrap();
        let tool_names: Vec<&str> = tools_reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(tool_names.contains(&"task-turn"), "missing task-turn tool");
        assert!(
            tool_names.contains(&"task-finish"),
            "missing task-finish tool"
        );

        // 2. Create interactive task via MCP `task-create`, in backlog, and move it to todo without its automatic
        // start: this fixture binds its copy itself.
        ensure_interactive_owner_env().await;
        let (created_task, is_err) = tool(
            &s,
            "task-create",
            json!({
                "project_id": project,
                "title": "Polish macOS sidebar",
                "status": "backlog",
                "mode": "manual",
                "runner": runner(MAC, TEMPLATE),
                "brief": READY,
                "objectives":command(),
                "owner": {
                    "environment_id": "env-interactive",
                    "thread_id": "thread-interactive-e2e",
                },
            }),
        )
        .await;
        assert!(!is_err, "{created_task}");
        let task_id = created_task["data"]["id"].as_i64().unwrap();
        assert_eq!(created_task["data"]["mode"], "manual");
        edit_loop(task_id).await;
        assert_eq!(created_task["data"]["interactive"]["phase"], "pending");
        // Its brief is approved through MCP `task-brief-review`, as a reviewer would.
        let (reviewed, is_err) = tool(
            &s,
            "task-brief-review",
            json!({"task": task_id, "version": 1, "verdict": "approved", "reviewer": "test-reviewer"}),
        )
        .await;
        assert!(!is_err, "{reviewed}");
        assert_eq!(reviewed["data"]["brief_review"]["state"], "approved");
        db::sql("UPDATE tasks SET status = 'todo' WHERE id = ?1")
            .unwrap()
            .bind(task_id)
            .statement()
            .await
            .unwrap();

        // Bind its active disposable macOS VM copy on `nick` (`nick-vm`) and start Turn 1 via MCP `task-start`.
        let instance_id =
            seed_mac_task_instance(project, task_id, &format!("task-{task_id}-mac")).await;
        let (started, is_err) = tool(&s, "task-start", json!({"task": task_id})).await;
        assert!(!is_err, "{started}");
        let op = lifecycle_done(&app, &started["operation"], "tasks.provision").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
        // Mark running (seed path bypassed `store::provisioned` only in this fixture; verify `prepare_start` moved it).
        let shown = show(&s, &json!(task_id)).await;
        assert_eq!(shown["status"], "running");
        assert_eq!(shown["instance_id"], instance_id);
        assert_eq!(shown["interactive"]["phase"], "working");
        assert_eq!(shown["interactive"]["turns"], 0);
        assert_eq!(shown["interactive"]["ready_to_finish"], false);
        assert_eq!(shown["interactive"]["agent"]["thread_id"], "thread-1");
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);

        let run_1 = shown["interactive"]["last_run_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // 3. Active turn rejection: both `task-turn` and `task-finish` refuse `409 tasks.turn_in_progress`.
        let (refused, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": "Too early"}),
        )
        .await;
        assert!(is_err, "{refused}");
        assert_eq!(refused["status"], 409);
        assert_eq!(refused["error"]["code"], "tasks.turn_in_progress");

        let (refused, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(is_err, "{refused}");
        assert_eq!(refused["status"], 409);
        assert_eq!(refused["error"]["code"], "tasks.turn_in_progress");

        // 4. Unanswered question/approval distinguishes from idle and blocks both `task-turn` and `task-finish`.
        observe(
            instance_id as u64,
            "ev-q1",
            "thread-1",
            Event::Input {
                request_id: "q-1".into(),
                run_id: Some(run_1.clone()),
            },
        )
        .await;
        let waiting_view = show(&s, &json!(task_id)).await;
        assert_eq!(waiting_view["interactive"]["phase"], "waiting_for_input");
        assert_eq!(waiting_view["needs_attention"], true);
        assert_eq!(waiting_view["attention"]["reason"], "agent_question");
        let (refused, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": "While asking"}),
        )
        .await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.awaiting_input",
            "{refused}"
        );
        let (refused, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.awaiting_input",
            "{refused}"
        );

        observe(
            instance_id as u64,
            "ev-q1-clear",
            "thread-1",
            Event::Cleared {
                request_id: "q-1".into(),
            },
        )
        .await;
        assert_eq!(
            show(&s, &json!(task_id)).await["interactive"]["phase"],
            "working"
        );

        // 5. Turn 1 finishes with delivery receipt COMMIT_1 -> enters `idle`; NO check, NO reviewer, NO cleanup!
        finish(
            instance_id as u64,
            "ev-t1-done",
            "thread-1",
            run_1,
            delivery_receipt(COMMIT_1),
        )
        .await;
        let idle_1 = show(&s, &json!(task_id)).await;
        assert_eq!(idle_1["status"], "running");
        assert_eq!(idle_1["instance_id"], instance_id);
        assert_eq!(idle_1["interactive"]["phase"], "idle");
        assert_eq!(idle_1["interactive"]["turns"], 1);
        assert_eq!(idle_1["interactive"]["candidate_commit"], COMMIT_1);
        assert_eq!(idle_1["interactive"]["ready_to_finish"], true);
        assert_eq!(idle_1["interactive"]["agent"]["state"], "idle");
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
            0,
            "interactive turn completion must not trigger tasks.check"
        );
        assert_eq!(
            conn_state.launches.load(Ordering::SeqCst),
            1,
            "no early reviewer launched"
        );

        // 6. Duplicate `task:start` while idle is safe: same guest, no second VM, no extra turn.
        let (dup_start, is_err) = tool(&s, "task-start", json!({"task": task_id})).await;
        assert!(!is_err, "{dup_start}");
        let dup_op = lifecycle_done(&app, &dup_start["operation"], "tasks.provision").await;
        assert_eq!(dup_op.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);
        assert_eq!(show(&s, &json!(task_id)).await["instance_id"], instance_id);

        // 7. Follow-up Turn 2 via MCP `task-turn` with `request_id`: reuses SAME guest & thread, hides prompt from views.
        let turn2_req = Uuid::new_v4();
        let secret_marker = "TOP_SECRET_CALLER_EDIT_INSTRUCTION_9921";
        let (turn2, is_err) = tool(
            &s,
            "task-turn",
            json!({
                "task": task_id,
                "prompt": format!("Adjust toolbar padding ({secret_marker})"),
                "request_id": turn2_req.to_string(),
            }),
        )
        .await;
        assert!(!is_err, "{turn2}");
        let op2 = lifecycle_done(&app, &turn2["operation"], "tasks.turn").await;
        assert_eq!(op2.status, orbit_extension::OperationStatus::Succeeded);
        let op2_record = db::get_operation(op2.id).await.unwrap().unwrap();
        let op2_result = op2_record.result.unwrap();
        assert_eq!(op2_result["thread_id"], "thread-1");
        assert_eq!(op2_result["deduplicated"], false);
        assert_eq!(
            conn_state.launches.load(Ordering::SeqCst),
            1,
            "same Conn thread reused"
        );
        assert_eq!(conn_state.sends.lock().unwrap().len(), 2);

        // Verify prompt text is NOT exposed on task:show, task:list, task:agent:list, or operations.
        let shown2 = show(&s, &json!(task_id)).await;
        assert!(!shown2.to_string().contains(secret_marker));
        let (_, listed) = call(&s, Method::GET, &format!("{T}?mode=manual"), None).await;
        assert!(!listed.to_string().contains(secret_marker));
        let (_, agents) = call(&s, Method::GET, &format!("{T}/{task_id}/agents"), None).await;
        assert!(!agents.to_string().contains(secret_marker));
        assert_eq!(agents["data"].as_array().unwrap().len(), 1);

        // Retrying same `request_id` + same prompt deduplicates without sending a second prompt.
        let (dup_turn2, is_err) = tool(
            &s,
            "task-turn",
            json!({
                "task": task_id,
                "prompt": format!("Adjust toolbar padding ({secret_marker})"),
                "request_id": turn2_req.to_string(),
            }),
        )
        .await;
        assert!(!is_err, "{dup_turn2}");
        let dup_op2 = lifecycle_done(&app, &dup_turn2["operation"], "tasks.turn").await;
        let dup_res = db::get_operation(dup_op2.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(dup_res["deduplicated"], true);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 2);

        // Reusing `request_id` with a different prompt refuses `409 tasks.idempotency_conflict`.
        let (conflict, is_err) = tool(
            &s,
            "task-turn",
            json!({
                "task": task_id,
                "prompt": "Different prompt",
                "request_id": turn2_req.to_string(),
            }),
        )
        .await;
        assert!(
            is_err && conflict["error"]["code"] == "tasks.idempotency_conflict",
            "{conflict}"
        );

        // 8. Turn 2 ends without a delivery receipt -> idle, candidate null, Finish refused `tasks.candidate_missing`.
        let run_2 = op2_result["run_id"].as_str().unwrap().to_owned();
        finish(
            instance_id as u64,
            "ev-t2-done",
            "thread-1",
            run_2,
            ReceiptFile::Missing,
        )
        .await;
        let idle_2 = show(&s, &json!(task_id)).await;
        assert_eq!(idle_2["interactive"]["phase"], "idle");
        assert_eq!(idle_2["interactive"]["turns"], 2);
        assert_eq!(idle_2["interactive"]["candidate_commit"], Value::Null);
        assert_eq!(idle_2["interactive"]["ready_to_finish"], false);
        assert_eq!(idle_2["needs_attention"], false);
        let (refused, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.candidate_missing",
            "{refused}"
        );

        // 9. Turn 3 via HTTP with `Idempotency-Key`, then finish with COMMIT_2.
        let turn3_res = s
            .app
            .request(Method::POST, format!("{T}/{task_id}/turns"))
            .header("Idempotency-Key", "turn-3-key")
            .json(json!({"prompt": "Commit final polish and write receipt."}))
            .await;
        assert_eq!(turn3_res.status(), StatusCode::ACCEPTED);
        let turn3_body: Value = serde_json::from_str(&turn3_res.text()).unwrap();
        let turn3_replay = s
            .app
            .request(Method::POST, format!("{T}/{task_id}/turns"))
            .header("Idempotency-Key", "turn-3-key")
            .json(json!({"prompt": "Commit final polish and write receipt."}))
            .await;
        assert_eq!(turn3_replay.status(), StatusCode::ACCEPTED);
        let turn3_replay_body: Value = serde_json::from_str(&turn3_replay.text()).unwrap();
        assert_eq!(turn3_body["data"]["id"], turn3_replay_body["data"]["id"]);

        let op3 = lifecycle_done(&app, &turn3_body["data"], "tasks.turn").await;
        assert_eq!(op3.status, orbit_extension::OperationStatus::Succeeded);
        let run_3 = db::get_operation(op3.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        finish(
            instance_id as u64,
            "ev-third-done",
            "thread-1",
            run_3,
            delivery_receipt(COMMIT_2),
        )
        .await;
        let idle_3 = show(&s, &json!(task_id)).await;
        assert_eq!(idle_3["interactive"]["phase"], "idle");
        assert_eq!(idle_3["interactive"]["turns"], 3);
        assert_eq!(idle_3["interactive"]["candidate_commit"], COMMIT_2);
        assert_eq!(idle_3["interactive"]["ready_to_finish"], true);

        // 10. Explicit Finish via MCP `task-finish` -> hands COMMIT_2 once to `tasks.check` -> independent Reviewer.
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_CHECK);
        let (finished, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(!is_err, "{finished}");
        let fin_op = lifecycle_done(&app, &finished["operation"], "tasks.finish").await;
        assert_eq!(fin_op.status, orbit_extension::OperationStatus::Succeeded);
        let fin_res = db::get_operation(fin_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(fin_res["candidate_commit"], COMMIT_2);
        assert_eq!(fin_res["already_finishing"], false);
        assert!(fin_res["check_operation_id"].is_string());

        s.bus.agent().unwrap().wait_for_held_receipt().await;
        let check_id = last_check().await;

        // Follow-ups after Finish are refused; duplicate Finish confirms without starting a second check.
        let (refused, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": "Too late"}),
        )
        .await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.already_finishing",
            "{refused}"
        );

        let (dup_fin, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(!is_err, "{dup_fin}");
        let dup_fin_op = lifecycle_done(&app, &dup_fin["operation"], "tasks.finish").await;
        let dup_fin_res = db::get_operation(dup_fin_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(dup_fin_res["already_finishing"], true);
        assert_eq!(dup_fin_res["check_operation_id"], check_id.to_string());
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
            1
        );

        // Release `instance.check` -> passes -> independent Reviewer launches on a NEW thread (`thread-2`).
        s.bus.release_held();
        let check_op = settle_check(&app, check_id).await;
        assert_eq!(check_op.status, db::Status::Succeeded);
        let reviewing = show(&s, &json!(task_id)).await;
        assert_eq!(reviewing["status"], "reviewing");
        assert_eq!(reviewing["interactive"]["phase"], "finishing");
        assert_eq!(
            conn_state.launches.load(Ordering::SeqCst),
            2,
            "independent reviewer launched"
        );

        let (_, agents_after) = call(&s, Method::GET, &format!("{T}/{task_id}/agents"), None).await;
        let list = agents_after["data"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["role"], "implementer");
        assert_eq!(list[0]["conn"]["thread_id"], "thread-1");
        assert_eq!(list[1]["role"], "reviewer");
        assert_eq!(list[1]["conn"]["thread_id"], "mcp:review:thread-2");

        // Independent reviewer approves COMMIT_2 -> task reaches `waiting_for_review` with guest still intact.
        let reviewer_run = conn_state
            .sends
            .lock()
            .unwrap()
            .iter()
            .rfind(|(t, _, _)| t == "mcp:review:thread-2")
            .unwrap()
            .1
            .clone();
        finish(
            instance_id as u64,
            "ev-rev-ok",
            "mcp:review:thread-2",
            reviewer_run,
            approval_receipt(COMMIT_2),
        )
        .await;
        let approved = show(&s, &json!(task_id)).await;
        assert_eq!(approved["status"], "waiting_for_review");
        assert_eq!(approved["instance_id"], instance_id);

        // The final approval publishes the task's one ready pull request at once, holding the task lock while it runs.
        // Let that publication settle before the duplicate Finish.
        for _ in 0..500 {
            if count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.sync' AND status NOT IN ('queued', 'running')").await
                == 1
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.sync'").await, 1, "one publication");

        // Duplicate Finish after Reviewer approval stays idempotent and never starts a second check.
        let mut finish_attempt = tool(&s, "task-finish", json!({"task": task_id})).await;
        for _ in 0..100 {
            if !(finish_attempt.1 && finish_attempt.0["error"]["code"] == "extension.busy") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            finish_attempt = tool(&s, "task-finish", json!({"task": task_id})).await;
        }
        let (post_fin, is_err) = finish_attempt;
        assert!(!is_err, "{post_fin}");
        lifecycle_done(&app, &post_fin["operation"], "tasks.finish").await;
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
            1
        );

        // 11. Automated old-path regression: omitted `mode` defaults to `automated`, refuses `task:turn`/`task:finish`,
        //     and automatically runs check -> reviewer on Turn 1 delivery receipt without explicit Finish.
        let auto_task = todo(&s, project, json!({})).await;
        let auto_id = auto_task["id"].as_i64().unwrap();
        assert_eq!(auto_task["mode"], "autopilot");
        assert_eq!(auto_task["interactive"], Value::Null);
        let (refused, is_err) =
            tool(&s, "task-turn", json!({"task": auto_id, "prompt": "No"})).await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.not_interactive",
            "{refused}"
        );
        let (refused, is_err) = tool(&s, "task-finish", json!({"task": auto_id})).await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.not_interactive",
            "{refused}"
        );

        let auto_instance =
            seed_mac_task_instance(project, auto_id, &format!("task-{auto_id}-auto")).await;
        let (auto_start, is_err) = tool(&s, "task-start", json!({"task": auto_id})).await;
        assert!(!is_err, "{auto_start}");
        lifecycle_done(&app, &auto_start["operation"], "tasks.provision").await;
        let (auto_thread, auto_run, _) = conn_state.sends.lock().unwrap().last().unwrap().clone();
        finish(
            auto_instance as u64,
            "ev-auto-done",
            &auto_thread,
            auto_run,
            delivery_receipt(COMMIT_1),
        )
        .await;
        let auto_check = last_check().await;
        assert_eq!(
            settle_check(&app, auto_check).await.status,
            db::Status::Succeeded
        );
        assert_eq!(show(&s, &json!(auto_id)).await["status"], "reviewing");
    })
    .await;

    server.abort();
}

/// Interactive task cancellation destroys the guest VM and releases its host VM slot; Hub restart preserves idle
/// interactive state and allows retrying an interrupted Finish check.
#[laravel::test(app = queue_app)]
async fn interactive_mac_task_cancellation_cleanup_and_restart_recovery(app: Application) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    set_project_runner(&s, runner(MAC, TEMPLATE)).await;

    let task = interactive_todo(&s, project, json!({})).await;
    let task_id = task["id"].as_i64().unwrap();
    let instance_id =
        seed_mac_task_instance(project, task_id, &format!("task-{task_id}-idle")).await;
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
    )
    .unwrap()
    .bind(task_id)
    .statement()
    .await
    .unwrap();
    let agent_id = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'gpt-6.2-sol', 'high', 'idle', ?2, 'thread-idle', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(task_id)
    .bind(format!("env-{instance_id}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task_id)
        .bind(
            json!({
                "work": task_id,
                "orchestration": {"implementer_agent": "per_task_group", "reviewer_agent": "per_task_group"},
                "interactive": {"turns": 2, "last_run_id": "run-2"},
                "step": {"InteractiveIdle": {"agent_id": agent_id, "candidate": {"handoff": 1, "commit": COMMIT_1}}},
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();

    // Hub restart reconciliation preserves durable interactive idle state untouched.
    orbit_hub_core::extensions::reconcile_enabled_runtimes().await;
    let after_restart = show(&s, &json!(task_id)).await;
    assert_eq!(after_restart["status"], "running");
    assert_eq!(after_restart["instance_id"], instance_id);
    assert_eq!(after_restart["interactive"]["phase"], "idle");
    assert_eq!(after_restart["interactive"]["turns"], 2);
    assert_eq!(after_restart["interactive"]["candidate_commit"], COMMIT_1);
    assert_eq!(after_restart["interactive"]["ready_to_finish"], true);

    // Cancelling while idle destroys the Mac VM, frees its slot, stops the agent, and blocks later turn/finish.
    let (status, body) = call(&s, Method::POST, &format!("{T}/{task_id}/cancel"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Succeeded);
    let destroyed = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .any(|r| r.kind == action::INSTANCE_DESTROY && r.params["instance_id"] == instance_id);
    assert!(destroyed, "cancel must destroy the interactive VM");
    assert_eq!(count("SELECT COUNT(*) FROM task_instances").await, 0);
    let cancelled = show(&s, &json!(task_id)).await;
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["interactive"]["phase"], "ended");
    assert_eq!(cancelled["interactive"]["ready_to_finish"], false);
    let (_, agents) = call(&s, Method::GET, &format!("{T}/{task_id}/agents"), None).await;
    assert_eq!(agents["data"][0]["state"], "stopped");

    let (status, body) = call(
        &s,
        Method::POST,
        &format!("{T}/{task_id}/turns"),
        Some(json!({"prompt": "after cancel"})),
    )
    .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_running")
    );
    let (status, body) = call(&s, Method::POST, &format!("{T}/{task_id}/finish"), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.not_finishable")
    );
}

/// Failed interactive turns refuse Finish (`tasks.turn_failed`) and recover on follow-up `task:turn`; an interrupted
/// Finish whose check never launched recovers cleanly when `task:finish` is retried after restart.
#[laravel::test(app = queue_app)]
async fn interactive_mac_task_recovers_failed_turn_and_interrupted_finish_after_restart(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    set_project_runner(&s, runner(MAC, TEMPLATE)).await;

    // 1. Interrupted Finish (committed `Step::Checking` with `operation: None` before crash/restart).
    let interrupted = interactive_todo(&s, project, json!({})).await;
    let interrupted_id = interrupted["id"].as_i64().unwrap();
    let instance_id = seed_mac_task_instance(
        project,
        interrupted_id,
        &format!("task-{interrupted_id}-rec"),
    )
    .await;
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
    )
    .unwrap()
    .bind(interrupted_id)
    .statement()
    .await
    .unwrap();
    let agent_id = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'gpt-6.2-sol', 'high', 'done', ?2, 'thread-rec', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(interrupted_id)
    .bind(format!("env-{instance_id}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let handoff_id = db::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?1, ?2, 'run-1', 'delivery', ?3, '{}', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(interrupted_id)
    .bind(agent_id)
    .bind(COMMIT_1)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(interrupted_id)
        .bind(
            json!({
                "work": interrupted_id,
                "orchestration": {"implementer_agent": "per_task_group", "reviewer_agent": "per_task_group"},
                "interactive": {"turns": 1, "last_run_id": "run-1", "finished_commit": COMMIT_1},
                "step": {"Checking": {"handoff": handoff_id, "commit": COMMIT_1, "operation": null}},
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();

    // Restart reconciliation flags CheckFailed; retrying `task:finish` starts `tasks.check` once for COMMIT_1.
    orbit_hub_core::extensions::reconcile_enabled_runtimes().await;
    assert_eq!(
        show(&s, &json!(interrupted_id)).await["attention"]["reason"],
        "check_failed"
    );
    s.bus.agent().unwrap().hold_kind(action::INSTANCE_CHECK);
    let (status, fin_body) = call(
        &s,
        Method::POST,
        &format!("{T}/{interrupted_id}/finish"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{fin_body}");
    let fin_op = lifecycle_done(&app, &fin_body["data"], "tasks.finish").await;
    assert_eq!(fin_op.status, orbit_extension::OperationStatus::Succeeded);
    let fin_res = db::get_operation(fin_op.id)
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap();
    assert_eq!(fin_res["already_finishing"], true);
    assert_eq!(fin_res["candidate_commit"], COMMIT_1);
    s.bus.agent().unwrap().wait_for_held_receipt().await;
    assert_eq!(
        count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
        1
    );
    s.bus.release_held();
    let _ = settle_check(&app, last_check().await).await;

    // 2. Failed interactive turn refuses Finish with `tasks.turn_failed`.
    let failed = interactive_todo(&s, project, json!({})).await;
    let failed_id = failed["id"].as_i64().unwrap();
    let failed_inst =
        seed_mac_task_instance(project, failed_id, &format!("task-{failed_id}-fail")).await;
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z',
            attention_reason = 'turn_failed', attention_since = '2026-01-01 00:00:00+00:00'
         WHERE id = ?1",
    )
    .unwrap()
    .bind(failed_id)
    .statement()
    .await
    .unwrap();
    let fail_agent = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'gpt-6.2-sol', 'high', 'failed', ?2, 'thread-fail', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(failed_id)
    .bind(format!("env-{failed_inst}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(failed_id)
        .bind(
            json!({
                "work": failed_id,
                "orchestration": {"implementer_agent": "per_task_group", "reviewer_agent": "per_task_group"},
                "interactive": {"turns": 0, "last_run_id": "run-fail"},
                "step": {"Agent": {"id": fail_agent, "candidate": null, "nudged": false, "turn": {"Accepted": {"run_id": "run-fail", "requests": [], "terminal": true}}}},
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();
    let failed_view = show(&s, &json!(failed_id)).await;
    assert_eq!(failed_view["interactive"]["phase"], "turn_failed");
    assert_eq!(failed_view["interactive"]["ready_to_finish"], false);
    let (status, body) = call(&s, Method::POST, &format!("{T}/{failed_id}/finish"), None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "tasks.turn_failed")
    );
}

/// Regression for lost-reply dispatch & early observations (Defects #1 and #2):
/// - First dispatch (`task:start`) creates `thread-1` + `run-1` in Conn, then loses its reply:
///   a new `task:turn` is refused (`tasks.dispatch_unacknowledged`) instead of launching a second contextless thread;
///   early completion on `thread-1` (with noise from an unrelated thread) is buffered durably across restart;
///   retrying `task:start` reuses the exact original `clientRequestId`, deduplicates `thread-1`/`run-1`, and replays
///   directly into `idle` with `candidate_commit` ready.
/// - Follow-up `task:turn` loses its reply after Conn starts `run-2`: private prompt text is never stored in DB or Activity;
///   different prompts/ids and `task:start`/`task:finish` refuse; stale `run-1` events are ignored; an early question on
///   `run-2` buffers across restart and replays on matching replay (`waiting_for_input`); cleared -> idle -> Turn 3 early
///   `TurnFailed` reconciles on prompt-matched replay into true terminal `turn_failed`, unblocking a new follow-up + Finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_mac_task_lost_ack_first_and_followup_reconciles_dedup_early_events_and_privacy()
 {
    let conn_state = Arc::new(ConnMcpState::default());
    let router = Router::new()
        .route("/mcp", post(conn_mcp_handler))
        .with_state(Arc::clone(&conn_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();
    let relay_for_agent = Arc::clone(&relay);
    let app = crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay_for_agent);
        let rt = runtime.clone();
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(|e| orbit_proto::ActionError::coded("conn.unavailable", e))?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "all checks green")),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let created = interactive_todo(&s, project, json!({})).await;
        let task_id = created["id"].as_i64().unwrap();
        let instance_id =
            seed_mac_task_instance(project, task_id, &format!("task-{task_id}-lost")).await;

        // 1. First dispatch loses its reply AFTER Conn launched `thread-1` and created `run-1`.
        conn_state.drop_send_replies.store(1, Ordering::SeqCst);
        let (status, started) = start(&s, &created).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let start_op = lifecycle_done(&app, &started["data"], "tasks.provision").await;
        assert_eq!(start_op.status, orbit_extension::OperationStatus::Succeeded);

        let after_lost_start = show(&s, &json!(task_id)).await;
        assert_eq!(after_lost_start["interactive"]["phase"], "dispatch_failed");
        assert_eq!(after_lost_start["interactive"]["ready_to_finish"], false);
        let pending_r0 = after_lost_start["interactive"]["pending_request_id"]
            .as_str()
            .expect("pending_request_id set on unacknowledged start")
            .to_owned();
        assert!(after_lost_start["interactive"]["agent"]["thread_id"].is_null());
        assert_eq!(after_lost_start["needs_attention"], true);
        assert_eq!(after_lost_start["attention"]["reason"], "turn_failed");
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        let run_1 = {
            let sends = conn_state.sends.lock().unwrap();
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].0, "thread-1");
            sends[0].1.clone()
        };

        // 2. A follow-up `task:turn` MUST refuse (`tasks.dispatch_unacknowledged`), never launch a second thread!
        let (refused, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": "Should not launch thread-2"}),
        )
        .await;
        assert!(
            is_err && refused["error"]["code"] == "tasks.dispatch_unacknowledged",
            "{refused}"
        );
        let (refused_fin, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(
            is_err && refused_fin["error"]["code"] == "tasks.dispatch_unacknowledged",
            "{refused_fin}"
        );
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);

        // 3. Before retry: an unrelated thread emits a completion AND `thread-1` completes `run_1` with COMMIT_1!
        finish(
            instance_id as u64,
            "ev-unrelated-thread",
            "thread-unrelated",
            "run-unrelated".into(),
            ReceiptFile::Missing,
        )
        .await;
        finish(
            instance_id as u64,
            "ev-t1-early-done",
            "thread-1",
            run_1.clone(),
            delivery_receipt(COMMIT_1),
        )
        .await;

        // 4. Simulate Hub restart (`reconcile_runtime`): keeps R0 and buffered completion intact.
        crate::extensions::reconcile_runtime("tasks").await;
        let still_pending = show(&s, &json!(task_id)).await;
        assert_eq!(still_pending["interactive"]["phase"], "dispatch_failed");
        assert_eq!(still_pending["interactive"]["pending_request_id"], pending_r0);

        // 5. Caller retries `task:start`: Conn deduplicates R0 -> returns `(thread-1, run_1)` with NO second launch,
        //    and Hub atomically replays the buffered `TurnFinished(run_1)` directly into `idle`!
        let (status, retry_start) = start(&s, &created).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{retry_start}");
        let retry_op = lifecycle_done(&app, &retry_start["data"], "tasks.provision").await;
        assert_eq!(retry_op.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(
            conn_state.launches.load(Ordering::SeqCst),
            1,
            "must reuse thread-1 via clientRequestId dedup"
        );
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);

        let idle_1 = show(&s, &json!(task_id)).await;
        assert_eq!(idle_1["interactive"]["phase"], "idle");
        assert_eq!(idle_1["interactive"]["turns"], 1);
        assert_eq!(idle_1["interactive"]["candidate_commit"], COMMIT_1);
        assert_eq!(idle_1["interactive"]["ready_to_finish"], true);
        assert_eq!(idle_1["interactive"]["pending_request_id"], Value::Null);
        assert_eq!(idle_1["interactive"]["last_run_id"], run_1);
        assert_eq!(idle_1["interactive"]["agent"]["thread_id"], "thread-1");
        assert_eq!(idle_1["needs_attention"], false);

        // 6. Follow-up Turn 2 loses its ack AFTER Conn accepts `run_2`. Verify private prompt NEVER enters DB/Activity.
        let req_2 = Uuid::new_v4();
        let secret_prompt = "PRIVATE_FOLLOWUP_PROMPT_NEVER_STORE_9911";
        conn_state.drop_send_replies.store(1, Ordering::SeqCst);
        let (t2_fail, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": secret_prompt, "request_id": req_2.to_string()}),
        )
        .await;
        assert!(!is_err, "{t2_fail}");
        let t2_fail_op = lifecycle_done(&app, &t2_fail["operation"], "tasks.turn").await;
        assert_eq!(t2_fail_op.status, orbit_extension::OperationStatus::Failed);

        let wf_text: String = db::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
            .unwrap()
            .bind(task_id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(
            !wf_text.contains(secret_prompt),
            "follow-up prompt must never be persisted in task_workflows: {wf_text}"
        );
        let needle = format!("%{secret_prompt}%");
        let op_leaks: i64 = db::sql(
            "SELECT COUNT(*) FROM operations WHERE params LIKE ?1 OR coalesce(result, '') LIKE ?1 OR coalesce(error, '') LIKE ?1",
        )
        .unwrap()
        .bind(&needle)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(op_leaks, 0);
        let act_leaks: i64 = db::sql(
            "SELECT COUNT(*) FROM activities WHERE command LIKE ?1 OR coalesce(message, '') LIKE ?1 OR properties LIKE ?1",
        )
        .unwrap()
        .bind(&needle)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(act_leaks, 0);

        let after_lost_t2 = show(&s, &json!(task_id)).await;
        assert_eq!(after_lost_t2["interactive"]["phase"], "dispatch_failed");
        assert_eq!(
            after_lost_t2["interactive"]["pending_request_id"],
            req_2.to_string()
        );
        assert!(!after_lost_t2.to_string().contains(secret_prompt));
        let run_2 = {
            let sends = conn_state.sends.lock().unwrap();
            assert_eq!(sends.len(), 2);
            assert_eq!(sends[1].0, "thread-1");
            sends[1].1.clone()
        };

        // 7. Refusals while Turn 2 is unacknowledged: different prompt, different id, same-id different prompt, start, finish.
        for (payload, expected_code) in [
            (
                json!({"task": task_id, "prompt": "Different prompt without id"}),
                "tasks.dispatch_unacknowledged",
            ),
            (
                json!({"task": task_id, "prompt": "Different prompt with new id", "request_id": Uuid::new_v4().to_string()}),
                "tasks.dispatch_unacknowledged",
            ),
            (
                json!({"task": task_id, "prompt": "Different prompt with same id", "request_id": req_2.to_string()}),
                "tasks.idempotency_conflict",
            ),
        ] {
            let (err, is_err) = tool(&s, "task-turn", payload).await;
            assert!(
                is_err && err["error"]["code"] == expected_code,
                "expected {expected_code}, got {err}"
            );
        }
        let (refused_fin, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(
            is_err && refused_fin["error"]["code"] == "tasks.dispatch_unacknowledged",
            "{refused_fin}"
        );
        let (status, bad_start) = start(&s, &created).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{bad_start}");
        let bad_start_op = lifecycle_done(&app, &bad_start["data"], "tasks.provision").await;
        assert_eq!(
            bad_start_op.status,
            orbit_extension::OperationStatus::Failed
        );

        // 8. Before retry: stale Turn 1 event is ignored; early question for `run_2` buffers across restart!
        finish(
            instance_id as u64,
            "ev-stale-run1",
            "thread-1",
            run_1.clone(),
            ReceiptFile::Missing,
        )
        .await;
        observe(
            instance_id as u64,
            "ev-t2-early-question",
            "thread-1",
            Event::Input {
                request_id: "q-early-2".into(),
                run_id: Some(run_2.clone()),
            },
        )
        .await;
        crate::extensions::reconcile_runtime("tasks").await;

        // 9. Replay `task:turn` with matching `request_id` and prompt -> dedup returns `(thread-1, run_2)`,
        //    and replays buffered `Input(q-early-2)` directly into `waiting_for_input`!
        let (t2_retry, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": secret_prompt, "request_id": req_2.to_string()}),
        )
        .await;
        assert!(!is_err, "{t2_retry}");
        let t2_retry_op = lifecycle_done(&app, &t2_retry["operation"], "tasks.turn").await;
        assert_eq!(
            t2_retry_op.status,
            orbit_extension::OperationStatus::Succeeded
        );
        let t2_res = db::get_operation(t2_retry_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(t2_res["deduplicated"], true);
        assert_eq!(t2_res["run_id"], run_2);
        assert_eq!(
            conn_state.sends.lock().unwrap().len(),
            2,
            "must deduplicate by clientRequestId without sending a duplicate turn"
        );

        let waiting = show(&s, &json!(task_id)).await;
        assert_eq!(waiting["interactive"]["phase"], "waiting_for_input");
        assert_eq!(waiting["interactive"]["pending_request_id"], Value::Null);
        assert_eq!(waiting["needs_attention"], true);
        assert_eq!(waiting["attention"]["reason"], "agent_question");
        let (err, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(is_err && err["error"]["code"] == "tasks.awaiting_input", "{err}");

        // Clear question and finish Turn 2.
        observe(
            instance_id as u64,
            "ev-t2-cleared",
            "thread-1",
            Event::Cleared {
                request_id: "q-early-2".into(),
            },
        )
        .await;
        finish(
            instance_id as u64,
            "ev-t2-done",
            "thread-1",
            run_2.clone(),
            delivery_receipt(COMMIT_2),
        )
        .await;
        let idle_2 = show(&s, &json!(task_id)).await;
        assert_eq!(idle_2["interactive"]["phase"], "idle");
        assert_eq!(idle_2["interactive"]["turns"], 2);
        assert_eq!(idle_2["interactive"]["candidate_commit"], COMMIT_2);

        // 10. Turn 3 (omitted `request_id`) loses ack AND receives early `Event::TurnFailed` BEFORE retry.
        //     Replaying the exact same prompt without `request_id` reconciles it into true terminal `turn_failed`,
        //     which then allows a brand-new follow-up prompt on the same `thread-1`.
        let upstream_prompt = "PRIVATE_RETRY_WITHOUT_ID_7722";
        conn_state.drop_send_replies.store(1, Ordering::SeqCst);
        let (upstream_fail, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": upstream_prompt}),
        )
        .await;
        assert!(!is_err, "{upstream_fail}");
        let upstream_fail_op = lifecycle_done(&app, &upstream_fail["operation"], "tasks.turn").await;
        assert_eq!(upstream_fail_op.status, orbit_extension::OperationStatus::Failed);
        let run_3 = {
            let sends = conn_state.sends.lock().unwrap();
            assert_eq!(sends.len(), 3);
            sends[2].1.clone()
        };
        observe(
            instance_id as u64,
            "ev-third-early-failed",
            "thread-1",
            Event::TurnFailed {
                run_id: run_3.clone(),
                error_class: Some("provider_error".into()),
                error_code: Some("overloaded".into()),
                error_reason: None,
            },
        )
        .await;

        // Replay exact matching prompt without request_id -> reconciles R3 and replays TurnFailed!
        let (upstream_retry, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": upstream_prompt}),
        )
        .await;
        assert!(!is_err, "{upstream_retry}");
        let upstream_retry_op = lifecycle_done(&app, &upstream_retry["operation"], "tasks.turn").await;
        assert_eq!(
            upstream_retry_op.status,
            orbit_extension::OperationStatus::Succeeded
        );
        assert_eq!(conn_state.sends.lock().unwrap().len(), 3);

        let terminal_failed = show(&s, &json!(task_id)).await;
        assert_eq!(terminal_failed["interactive"]["phase"], "turn_failed");
        assert_eq!(terminal_failed["interactive"]["pending_request_id"], Value::Null);
        assert_eq!(terminal_failed["needs_attention"], true);
        let (err, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(is_err && err["error"]["code"] == "tasks.turn_failed", "{err}");

        // Now that it is a confirmed terminal run failure, a NEW follow-up prompt succeeds on the same `thread-1`.
        let (t4, is_err) = tool(
            &s,
            "task-turn",
            json!({"task": task_id, "prompt": "Recover cleanly and commit"}),
        )
        .await;
        assert!(!is_err, "{t4}");
        let t4_op = lifecycle_done(&app, &t4["operation"], "tasks.turn").await;
        assert_eq!(t4_op.status, orbit_extension::OperationStatus::Succeeded);
        let run_4 = db::get_operation(t4_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap()["run_id"]
            .as_str()
            .unwrap()
            .to_owned();
        finish(
            instance_id as u64,
            "ev-t4-done",
            "thread-1",
            run_4,
            delivery_receipt(COMMIT_2),
        )
        .await;
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);

        let (fin, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(!is_err, "{fin}");
        let fin_op = lifecycle_done(&app, &fin["operation"], "tasks.finish").await;
        assert_eq!(fin_op.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
            1
        );
    })
    .await;
    server.abort();
}

/// Automated task regression: if the initial turn loses its ack after Conn started `run-1` and `TurnFinished`
/// arrives before retry/restart, retrying `task:start` deduplicates via `clientRequestId` and replays directly
/// into `Step::Checking` + `tasks.check` without leaving the run stuck in `Turn::Accepted { terminal: false }`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automated_task_lost_ack_with_early_completion_replays_into_checking_after_restart() {
    let conn_state = Arc::new(ConnMcpState::default());
    let router = Router::new()
        .route("/mcp", post(conn_mcp_handler))
        .with_state(Arc::clone(&conn_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();
    let relay_for_agent = Arc::clone(&relay);
    let app = crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay_for_agent);
        let rt = runtime.clone();
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(|e| orbit_proto::ActionError::coded("conn.unavailable", e))?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "checks ok")),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let auto = todo(&s, project, json!({})).await;
        let task_id = auto["id"].as_i64().unwrap();
        let instance_id =
            seed_mac_task_instance(project, task_id, &format!("task-{task_id}-auto")).await;

        conn_state.drop_send_replies.store(1, Ordering::SeqCst);
        let (status, started) = start(&s, &auto).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{started}");
        let op = lifecycle_done(&app, &started["data"], "tasks.provision").await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
        let run_1 = conn_state.sends.lock().unwrap()[0].1.clone();

        // Early TurnFinished arrives while Turn::Pending (before ack) and across simulated restart.
        finish(
            instance_id as u64,
            "ev-auto-early-done",
            "thread-1",
            run_1,
            delivery_receipt(COMMIT_1),
        )
        .await;
        crate::extensions::reconcile_runtime("tasks").await;

        // Retrying `task:start` deduplicates `thread-1`/`run_1` and immediately launches `tasks.check`.
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_CHECK);
        let (status, retry) = start(&s, &auto).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
        let retry_op = lifecycle_done(&app, &retry["data"], "tasks.provision").await;
        assert_eq!(retry_op.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);
        s.bus.agent().unwrap().wait_for_held_receipt().await;
        assert_eq!(
            count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await,
            1
        );
        s.bus.release_held();
        let _ = settle_check(&app, last_check().await).await;
    })
    .await;
    server.abort();
}

/// The folders a check order may name in [`check_folder_app`]'s guests: the checkout root and a live web folder. The
/// retired `apps/hud` web root is absent, as on task 74's instance.
const PRESENT_FOLDERS: [&str; 2] = ["/srv/workspace", "/srv/workspace/apps/desk"];

/// A fake node that answers `instance.check` as the agents do: it refuses before running anything unless the order names
/// the clean candidate (`COMMIT_1`) and a folder that exists, and it accepts reviewer turns.
fn check_folder_app() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_CHECK => {
                let folder = params["application"].as_str().unwrap();
                if params["candidate_commit"] != COMMIT_1 || !PRESENT_FOLDERS.contains(&folder) {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.check_candidate_unavailable",
                        "The delivery must name the current commit in a clean task checkout with an accessible application folder.",
                    ));
                }
                Ok(super::check_answer(params, 0, "swift tests green"))
            }
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => Ok(json!({
                "thread_id": format!("mcp:review:reviewer-{}", params["instance_id"]),
                "run_id": params["request_id"],
            })),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Finishing an idle interactive task whose candidate is `commit`, on `host`, sends exactly one `instance.check`. Returns
/// its parameters, the settled `tasks.check` and the task.
async fn finish_and_capture_check(
    app: &Application,
    s: &TestState,
    project: i64,
    host: &str,
    instance_root: Option<&str>,
    commit: &str,
) -> (Value, db::Operation, Value) {
    let task = interactive_todo(s, project, json!({})).await;
    let task_id = task["id"].as_i64().unwrap();
    let instance_id =
        seed_task_instance(host, project, task_id, &format!("task-{task_id}-check")).await;
    if let Some(root) = instance_root {
        db::sql("UPDATE instances SET root = ?1 WHERE id = ?2")
            .unwrap()
            .bind(root)
            .bind(instance_id)
            .statement()
            .await
            .unwrap();
    }
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
    )
    .unwrap()
    .bind(task_id)
    .statement()
    .await
    .unwrap();
    let agent_id = db::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, environment_id, conversation_id, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'gpt-6.2-sol', 'high', 'idle', ?2, ?3, '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(task_id)
    .bind(format!("env-{instance_id}"))
    .bind(format!("thread-{task_id}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let handoff_id = db::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?1, ?2, 'run-1', 'delivery', ?3, '{}', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .bind(task_id)
    .bind(agent_id)
    .bind(commit)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task_id)
        .bind(
            json!({
                "work": task_id,
                "orchestration": {"implementer_agent": "per_task_group", "reviewer_agent": "per_task_group"},
                "interactive": {"turns": 1, "last_run_id": "run-1"},
                "step": {"InteractiveIdle": {"agent_id": agent_id, "candidate": {"handoff": handoff_id, "commit": commit}}},
            })
            .to_string(),
        )
        .statement()
        .await
        .unwrap();

    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let (status, body) = call(s, Method::POST, &format!("{T}/{task_id}/finish"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let finish = lifecycle_done(app, &body["data"], "tasks.finish").await;
    assert_eq!(finish.status, orbit_extension::OperationStatus::Succeeded);
    let check = settle_check(app, last_check().await).await;
    let orders: Vec<_> = agent.runs().split_off(before);
    let checks: Vec<_> = orders
        .iter()
        .filter(|r| r.kind == action::INSTANCE_CHECK)
        .collect();
    assert_eq!(
        checks.len(),
        1,
        "one check order, no retry in another folder"
    );
    assert_eq!(checks[0].node, host);
    assert!(
        orders.iter().all(|r| r.kind != action::INSTANCE_CREATE),
        "Finish never makes a new VM"
    );
    let turns = orders
        .iter()
        .filter(|r| r.kind == rpc::kind::TASK_TURN)
        .map(|r| r.params.clone())
        .collect::<Vec<_>>();
    let mut shown = show(s, &json!(task_id)).await;
    shown["turns_sent"] = json!(turns);
    (checks[0].params.clone(), check, shown)
}

async fn set_task_check(s: &TestState, command: Option<&str>) {
    let (status, body) = call(
        s,
        Method::PATCH,
        "/api/v1/projects/shop",
        Some(json!({"task_check": command})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["task_check"], json!(command));
}

fn assert_checked(check: &db::Operation, shown: &Value) {
    assert_eq!(check.status, db::Status::Succeeded, "{check:?}");
    assert_eq!(shown["status"], "reviewing", "{shown}");
    let turns = shown["turns_sent"].as_array().unwrap();
    assert_eq!(
        turns.len(),
        1,
        "exactly one review and no new implementation turn"
    );
    let prompt = turns[0]["prompt"].as_str().unwrap();
    assert!(prompt.contains(&format!("Independently review checked commit {COMMIT_1}")));
    assert!(prompt.contains("Objective tests: passed"));
    assert!(prompt.contains("| verified tests"));
    // Finish goes on to the review with or without a Project check, and says which it was.
    let kept = &shown["evidence"]["checks"][0];
    let unconfigured = kept["status"] == "unconfigured";
    assert!(unconfigured || kept["status"] == "passed", "{kept}");
    assert_eq!(kept["exit_code"].is_null(), unconfigured);
    let warned = prompt.contains("Warning — No Project check configured");
    assert_eq!(warned, unconfigured, "{prompt}");
}

fn assert_refused(check: &db::Operation, shown: &Value) {
    assert_eq!(check.status, db::Status::Failed, "{check:?}");
    assert_eq!(
        check.error_code.as_deref(),
        Some("instance.check_candidate_unavailable")
    );
    assert_eq!(shown["status"], "running", "{shown}");
    assert_eq!(shown["attention"]["reason"], "check_failed", "{shown}");
    assert_eq!(
        shown["turns_sent"],
        json!([]),
        "no review after a refused check"
    );
}

/// Regression for task 74: a macOS check with no Project command verifies the candidate at the checkout root, so a
/// retired web root inherited from the Project cannot block Finish. The order keeps the locked SHA, and the node's
/// commit, HEAD and clean-tree refusal still fails a dirty or wrong candidate. A configured command keeps the effective
/// application folder (an Instance's own root first) and fails normally when it is missing; Linux is unchanged.
#[laravel::test(app = check_folder_app)]
async fn mac_commandless_check_verifies_the_candidate_at_the_checkout_root(app: Application) {
    const LINUX: &str = "linux-runner";
    let (s, project) = ready(&app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    node(&s, LINUX, "linux", true).await;
    set_project_runner(&s, runner(MAC, TEMPLATE)).await;
    db::sql("UPDATE projects SET root = 'apps/hud/public' WHERE slug = 'shop'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // Each Finish seeds its own task instance on `task-<task>-check`, which the order names as its branch.
    let order = |application: &str,
                 commit: &str,
                 command: Option<&str>,
                 instance: &Value,
                 shown: &Value| {
        json!({
            "instance_id": instance, "candidate_commit": commit,
            "application": application, "command": command,
            "branch": format!("task-{}-check", shown["id"]),
            "objectives": [{"id":"tests", "command":"cargo test", "directory":"."}],
        })
    };

    // Mac, no command, inherited missing web root: the checkout root and the locked SHA; one review follows.
    set_task_check(&s, None).await;
    let (params, check, shown) =
        finish_and_capture_check(&app, &s, project, MAC, None, COMMIT_1).await;
    assert_eq!(
        params,
        order(
            "/srv/workspace",
            COMMIT_1,
            None,
            &params["instance_id"],
            &shown
        )
    );
    assert_checked(&check, &shown);

    // A dirty or wrong candidate still fails the node's verification at the checkout root, with its SHA unchanged.
    let (params, check, shown) =
        finish_and_capture_check(&app, &s, project, MAC, None, COMMIT_2).await;
    assert_eq!(
        params,
        order(
            "/srv/workspace",
            COMMIT_2,
            None,
            &params["instance_id"],
            &shown
        )
    );
    assert_refused(&check, &shown);

    // A configured command keeps the application folder and fails normally when that folder is missing.
    set_task_check(&s, Some("swift test")).await;
    let (params, check, shown) =
        finish_and_capture_check(&app, &s, project, MAC, None, COMMIT_1).await;
    assert_eq!(
        params,
        order(
            "/srv/workspace/apps/hud",
            COMMIT_1,
            Some("swift test"),
            &params["instance_id"],
            &shown
        )
    );
    assert_refused(&check, &shown);

    // An Instance's own root overrides the Project's for a configured command.
    let (params, check, shown) =
        finish_and_capture_check(&app, &s, project, MAC, Some("apps/desk/public"), COMMIT_1).await;
    assert_eq!(
        params,
        order(
            "/srv/workspace/apps/desk",
            COMMIT_1,
            Some("swift test"),
            &params["instance_id"],
            &shown
        )
    );
    assert_checked(&check, &shown);

    // Linux without a command keeps the application folder, as before.
    set_task_check(&s, None).await;
    let (params, check, shown) =
        finish_and_capture_check(&app, &s, project, LINUX, None, COMMIT_1).await;
    assert_eq!(
        params,
        order(
            "/srv/workspace/apps/hud",
            COMMIT_1,
            None,
            &params["instance_id"],
            &shown
        )
    );
    assert_refused(&check, &shown);
}

// ---- interactive web tasks on a restricted Linux copy with a private preview ----

const DEV: &str = "dev";

/// What an app-dev node answers for a Linux copy it made: its container, address, checkout and Conn environment.
fn copy_made(params: &Value) -> Value {
    json!({
        "container": format!("instance-{}", params["instance_id"]),
        "address": "10.253.0.32",
        "branch": params["branch"],
        "commit": COMMIT_1,
        "conn": {"environment_id": format!("env-{}", params["instance_id"])},
        "started": [],
    })
}

/// An online `app-dev` node with a private address, and Project `slug`'s active development default on it.
async fn web_default(s: &TestState, slug: &str, kind: &str) -> (i64, i64) {
    let now = Utc::now();
    if db::get_node(DEV).await.unwrap().is_none() {
        db::insert_node(DEV, "10.44.0.5", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role(DEV, "app-dev", "active", now).await.unwrap();
        db::record_seal_key(DEV, &s.bus.agent().unwrap().seal_key(DEV))
            .await
            .unwrap();
        crate::presence::test_seen(DEV, "0.1.0", now).await.unwrap();
    }
    let default = orbit_hub_test_support::instance_on(DEV, slug, kind, "active").await;
    db::instances::set_seed(default, &format!("seed-{COMMIT_1}"), COMMIT_1, now)
        .await
        .unwrap();
    let project = db::instances::get(default)
        .await
        .unwrap()
        .unwrap()
        .project_id;
    for extension in ["ai-router", "tasks"] {
        let path = format!("/api/v1/extensions/{extension}/enable");
        let (status, body) = call(s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    (default, project)
}

/// An interactive web task's active restricted copy on [`DEV`], its live private preview Route and its reservation,
/// as a start that went through leaves them.
async fn seed_web_copy(project: i64, default: i64, task_id: i64, name: &str) -> i64 {
    let now = Utc::now();
    let domain = format!("{name}.orbit");
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: DEV.into(),
            worker_node: None,
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: Some(domain.clone()),
            source_instance_id: Some(default),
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
    db::conn::reserve(instance.id, DEV, "10.44.0.5", (3800, 3899), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    let route = db::routes::insert(
        &db::routes::NewRoute {
            domain,
            publication: "private".into(),
            node: DEV.into(),
            instance_id: Some(instance.id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task_id)
        .bind(name)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    instance.id
}

async fn start_with(s: &TestState, task: i64, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, &format!("{T}/{task}/start"), body).await
}

/// Full isolated Hub HTTP + MCP + real `orbit_agent::conn_relay::Relay` run of an interactive web task with no macOS
/// runner: a restricted Linux copy of the default with its private preview Route, edits on the same copy, thread and
/// URL, no delivery before Finish, Finish holding the latest candidate without publication, and cancellation
/// removing the copy, its Route and the preview.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_task_edit_interactive_web_task_edits_a_private_linux_preview_until_finish() {
    let conn_state = Arc::new(ConnMcpState::default());
    let router = Router::new()
        .route("/mcp", post(conn_mcp_handler))
        .with_state(Arc::clone(&conn_state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();
    let app = crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay);
        let rt = runtime.clone();
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(|e| orbit_proto::ActionError::coded("conn.unavailable", e))?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            action::INSTANCE_CREATE => Ok(copy_made(params)),
            action::INSTANCE_CHECK => Ok(super::check_answer(params, 0, "all checks green")),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let s = crate::api::tests::state(&app).await;
        let (default, project) = web_default(&s, "site", "laravel-app").await;

        // A web Project's interactive task without a macOS runner is offered Start and starts on Linux.
        let task = interactive_todo(&s, project, json!({})).await;
        let task_id = task["id"].as_i64().unwrap();
        assert_eq!(task["interactive"]["preview"], Value::Null);
        assert_eq!(
            show(&s, &json!(task_id)).await["hub"]["available_actions"],
            json!(["start", "cancel"])
        );
        let (edited, err) = tool(&s, "task-update", json!({"task":task_id,"title":"Corrected preview"})).await;
        assert!(!err, "{edited}");
        assert_eq!(edited["data"]["brief_review"]["state"], "pending");
        // A start names no node: core alone places every Linux task copy.
        let (status, refused) =
            start_with(&s, task_id, Some(json!({"destination": {"node": DEV}}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(reserved(&json!(task_id)).await, None);

        // The copy core placed on [`DEV`] (provisioning itself is proven in
        // `interactive_web_start_places_a_restricted_copy_with_its_private_route`): seeded here.
        let name = format!("task-{task_id}-web");
        let instance_id = seed_web_copy(project, default, task_id, &name).await;
        let url = format!("https://{name}.orbit");
        let (started, is_err) = tool(&s, "task-start", json!({"task": task_id})).await;
        assert!(!is_err, "{started}");
        let op = lifecycle_done(&app, &started["operation"], "tasks.provision").await;
        super::task_settled(&app, &json!(task_id)).await;
        assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded, "{op:?}");
        let result = db::get_operation(op.id).await.unwrap().unwrap().result.unwrap();
        assert_eq!(result["preview_url"], url, "{result}");
        let shown = show(&s, &json!(task_id)).await;
        assert_eq!(shown["title"], "Corrected preview");
        assert_eq!(shown["brief_review"]["state"], "pending");
        assert_eq!(shown["status"], "running");
        assert_eq!(shown["instance_id"], instance_id);
        assert_eq!(shown["interactive"]["preview"], json!({"url": url, "node": DEV}));
        assert_eq!(
            shown["interactive"]["agent"]["link"],
            format!("conn://thread/env-{instance_id}/thread-1"),
            "{shown}"
        );

        // An early Finish while turn 1 (marker A) works is refused.
        let (refused, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(is_err && refused["error"]["code"] == "tasks.turn_in_progress", "{refused}");
        let run_1 = shown["interactive"]["last_run_id"].as_str().unwrap().to_owned();
        finish_on(DEV, instance_id as u64, "web-t1", "thread-1", run_1, delivery_receipt(COMMIT_1)).await;
        let idle = show(&s, &json!(task_id)).await;
        assert_eq!(idle["interactive"]["phase"], "idle");
        assert_eq!(idle["interactive"]["candidate_commit"], COMMIT_1);
        assert_eq!(idle["interactive"]["preview"]["url"], url);

        // Turn 2 (marker B) on the same copy, thread and URL; replaying its request UUID sends nothing more.
        let request = Uuid::new_v4().to_string();
        let turn = json!({"task": task_id, "prompt": "Add marker B next to marker A.", "request_id": request});
        let (sent, is_err) = tool(&s, "task-turn", turn.clone()).await;
        assert!(!is_err, "{sent}");
        let op2 = lifecycle_done(&app, &sent["operation"], "tasks.turn").await;
        super::task_settled(&app, &json!(task_id)).await;
        let reply = db::get_operation(op2.id).await.unwrap().unwrap().result.unwrap();
        assert_eq!(reply["thread_id"], "thread-1");
        let (replayed, is_err) = tool(&s, "task-turn", turn).await;
        assert!(!is_err, "{replayed}");
        let op3 = lifecycle_done(&app, &replayed["operation"], "tasks.turn").await;
        let again = db::get_operation(op3.id).await.unwrap().unwrap().result.unwrap();
        assert_eq!(again["deduplicated"], true);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 2, "one new turn");
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        finish_on(DEV, instance_id as u64, "web-t2", "thread-1", reply["run_id"].as_str().unwrap().into(), delivery_receipt(COMMIT_2)).await;

        // A Hub restart keeps the idle task, its copy and its preview; nothing was delivered before Finish.
        crate::extensions::reconcile_runtime("tasks").await;
        crate::extensions::settle_background().await;
        let idle = show(&s, &json!(task_id)).await;
        assert_eq!(idle["interactive"]["phase"], "idle");
        assert_eq!(idle["interactive"]["turns"], 2);
        assert_eq!(idle["interactive"]["candidate_commit"], COMMIT_2);
        assert_eq!(idle["interactive"]["preview"], json!({"url": url, "node": DEV}));
        assert_eq!(idle["instance_id"], instance_id);
        assert_eq!(idle["pull_request"], Value::Null);
        assert_eq!(count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.check'").await, 0);
        let creates = s.bus.agent().unwrap().runs().into_iter()
            .filter(|r| r.kind == action::INSTANCE_CREATE).count();
        assert_eq!(creates, 0, "no second copy");

        // Finish hands the latest candidate (A+B) to check and an independent reviewer, and publishes nothing.
        let (finished, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(!is_err, "{finished}");
        let fin = lifecycle_done(&app, &finished["operation"], "tasks.finish").await;
        super::task_settled(&app, &json!(task_id)).await;
        let fin = db::get_operation(fin.id).await.unwrap().unwrap().result.unwrap();
        assert_eq!(fin["candidate_commit"], COMMIT_2);
        let check = settle_check(&app, last_check().await).await;
        assert_eq!(check.status, db::Status::Succeeded);
        let (refused, is_err) = tool(&s, "task-turn", json!({"task": task_id, "prompt": "Too late"})).await;
        assert!(is_err && refused["error"]["code"] == "tasks.already_finishing", "{refused}");
        let reviewer_run = conn_state.sends.lock().unwrap().iter()
            .rfind(|(t, _, _)| t == "mcp:review:thread-2").unwrap().1.clone();
        finish_on(DEV, instance_id as u64, "web-review", "mcp:review:thread-2", reviewer_run, approval_receipt(COMMIT_2)).await;
        // The final approval publishes the task's one ready pull request at once. The fake node exports no task branch,
        // so that publication fails and flags `publish_failed`; nothing merges.
        let mut approved = show(&s, &json!(task_id)).await;
        for _ in 0..500 {
            if approved["attention"]["reason"] == "publish_failed" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            approved = show(&s, &json!(task_id)).await;
        }
        assert_eq!(approved["status"], "waiting_for_review");
        assert_eq!(approved["attention"]["reason"], "publish_failed", "{approved}");
        assert_eq!(approved["pull_request"], Value::Null, "no pull request or merge");
        assert_eq!(approved["interactive"]["preview"]["url"], url, "the preview stays through review");
        assert_eq!(count("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.sync'").await, 1, "one publication");

        // Cancel destroys the copy, withdraws only its Route and ends the preview.
        let (status, body) = call(&s, Method::POST, &format!("{T}/{task_id}/cancel"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        // The failed publication parked the copy, so the cancel may wake it once to read its work before it goes on.
        lifecycle_done(&app, &body["data"], "tasks.cancel").await;
        let mut gone = show(&s, &json!(task_id)).await;
        for _ in 0..500 {
            if gone["status"] == "cancelled" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            gone = show(&s, &json!(task_id)).await;
        }
        assert_eq!(gone["status"], "cancelled");
        assert_eq!(gone["interactive"]["preview"], Value::Null);
        assert!(db::instances::get(instance_id).await.unwrap().is_none());
        assert!(db::routes::for_instance(instance_id).await.unwrap().is_empty());
        assert!(db::instances::get(default).await.unwrap().is_some(), "the default stays");
        assert_eq!(reserved(&json!(task_id)).await, None);
    })
    .await;

    server.abort();
}

/// A manual task runs anywhere: one of a package, which serves no web, gets a Linux copy without a preview domain.
#[laravel::test(app = linux_app)]
async fn manual_package_task_starts_on_linux_without_a_preview(app: Application) {
    let s = crate::api::tests::state(&app).await;
    let (_, project) = web_default(&s, "lib", "laravel-package").await;
    task_settings(DEV, Some(true), Some(1)).await;
    let task = interactive_todo(&s, project, json!({})).await;
    let (status, body) = start_with(&s, task["id"].as_i64().unwrap(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    created(&s, 1).await;
    let name = reserved(&task["id"]).await.unwrap();
    let copy = copy_live(project, &name).await;
    assert_eq!((copy.node.as_str(), copy.domain), (DEV, None));
    assert!(db::routes::for_instance(copy.id).await.unwrap().is_empty());
    lifecycle_done(&app, &body["data"], "tasks.provision").await;
    let shown = show(&s, &task["id"]).await;
    assert_eq!(shown["mode"], "manual");
    assert_eq!(shown["interactive"]["preview"], Value::Null, "{shown}");
}

/// What a Linux app-dev node answers: a copy it made, and the steps of a replica refresh it carries out.
fn linux_answers(kind: &str, p: &Value) -> Result<Value, orbit_proto::ActionError> {
    Ok(match kind {
        action::INSTANCE_CREATE => copy_made(p),
        action::INSTANCE_REPLICA => {
            let identity = json!({"container": "c".repeat(64), "inner": null});
            match p["action"]["step"].as_str().unwrap_or_default() {
                "cleanup" => json!({"generation": p["plan"]["generation"]}),
                "probe" => json!("192.168.42.11"),
                "inspect" => identity,
                "offer" => json!({"sealed": "fixture", "operation": "fixture"}),
                "verify" => json!({"generation": p["plan"]["generation"], "identity": identity}),
                _ => json!({}),
            }
        }
        _ => json!({}),
    })
}

fn linux_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(linux_answers);
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Sets a Linux node's task settings, as `node:update` does.
async fn task_settings(node: &str, enabled: Option<bool>, slots: Option<u16>) {
    let mut settings = db::get_node(node).await.unwrap().unwrap().settings;
    settings.task_instances = enabled;
    settings.task_slots = slots;
    db::node_settings::set_settings(node, &settings)
        .await
        .unwrap();
}

/// Waits until the provision's copy is active with its Route live, as core's create leaves it.
async fn copy_live(project: i64, name: &str) -> db::instances::Instance {
    for _ in 0..500 {
        if let Some(copy) = db::instances::by_name(project, name).await.unwrap()
            && copy.status == "active"
            && db::routes::for_instance(copy.id)
                .await
                .unwrap()
                .iter()
                .all(|r| r.status == "active")
        {
            return copy;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the copy {name} did not become active");
}

/// A start of an interactive web task without a macOS runner asks core for a restricted copy of the default, placed
/// by the one Linux task placement rule, with the copy's own private Route under the suffix. The copy takes a task
/// slot like any Linux task copy: a second interactive web start on the full node waits in the Linux FIFO queue. The
/// preview shows once the task records its active copy.
#[laravel::test(app = linux_app)]
async fn interactive_web_start_places_a_restricted_copy_with_its_private_route(app: Application) {
    let s = crate::api::tests::state(&app).await;
    let (default, project) = web_default(&s, "site", "laravel-app").await;
    task_settings(DEV, Some(true), Some(1)).await;
    let task = interactive_todo(&s, project, json!({})).await;
    let task_id = task["id"].as_i64().unwrap();
    let (status, body) = start_with(&s, task_id, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    created(&s, 1).await;
    let orders = creates(&s);
    assert_eq!(orders[0].node, DEV);
    assert!(orders[0].params.get("vm_template").is_none());
    let name = reserved(&task["id"]).await.unwrap();
    let copy = copy_live(project, &name).await;
    assert_eq!(copy.node, DEV);
    assert_eq!(
        copy.domain.as_deref(),
        Some(format!("{name}.orbit").as_str())
    );
    assert_eq!(copy.source_instance_id, Some(default));
    assert!(db::instances::restricted_guest(copy.id).await.unwrap());
    let routes = db::routes::for_instance(copy.id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(
        (
            routes[0].domain.clone(),
            routes[0].publication.as_str(),
            routes[0].node.as_str()
        ),
        (format!("{name}.orbit"), "private", DEV)
    );
    lifecycle_done(&app, &body["data"], "tasks.provision").await;
    let shown = show(&s, &task["id"]).await;
    assert_eq!(
        shown["interactive"]["preview"],
        json!({"url": format!("https://{name}.orbit"), "node": DEV}),
        "{shown}"
    );

    // The copy holds DEV's only task slot: the next interactive web start waits in the Linux FIFO queue.
    let next = interactive_todo(&s, project, json!({})).await;
    let result = super::start_task(&app, &s, &next["id"], None).await;
    assert_eq!(
        result["waiting"]["code"], "instance.task_capacity_reached",
        "{result}"
    );
    let waiting = show(&s, &next["id"]).await;
    assert_eq!(waiting["status"], "todo", "{waiting}");
    assert_eq!(waiting["start_waiting"]["position"], 1, "{waiting}");
    assert_eq!(waiting["interactive"]["preview"], Value::Null);
    assert_eq!(creates(&s).len(), 1, "no copy while the node is full");
}

/// Where [`an_interactive_web_copy_follows_dynamic_placement_to_a_ready_replica`] numbers its Project and tasks.
const REPLICA_IDS: i64 = 5000;

/// An interactive web task's copy goes where core's Linux task placement puts it: with the default's node opted out and
/// a node holding a ready replica opted in, the copy and its private preview Route are made on the replica's node.
#[laravel::test(app = linux_app)]
async fn an_interactive_web_copy_follows_dynamic_placement_to_a_ready_replica(app: Application) {
    use super::ids_from;
    use crate::db::clusters;

    let s = crate::api::tests::state(&app).await;
    ids_from(REPLICA_IDS, "project").await;
    ids_from(REPLICA_IDS, "task").await;
    let (default, project) = web_default(&s, "replicated", "laravel-app").await;
    let now = Utc::now();
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "local".into(),
            tld: None,
        },
        now,
    )
    .await
    .unwrap();
    clusters::add_member(cluster, DEV, now).await.unwrap();
    db::node_settings::set_lan_ip(DEV, Some("192.168.42.10".parse().unwrap()))
        .await
        .unwrap();
    db::insert_node("remote", "10.44.0.7", &["app-dev".into()], now)
        .await
        .unwrap();
    db::set_role("remote", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("remote", &s.bus.agent().unwrap().seal_key("remote"))
        .await
        .unwrap();
    crate::presence::test_seen("remote", "0.1.0", now)
        .await
        .unwrap();
    clusters::add_member(cluster, "remote", now).await.unwrap();
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let (status, body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{default}/replicas"),
        Some(json!({"destination": "remote", "enabled": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let replica = body["data"]["id"].as_str().unwrap().parse().unwrap();
    let done = host
        .wait_operation(replica, std::time::Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    task_settings(DEV, Some(false), None).await;
    task_settings("remote", Some(true), Some(2)).await;

    let task = interactive_todo(&s, project, json!({})).await;
    let (status, body) = start_with(&s, task["id"].as_i64().unwrap(), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    created(&s, 1).await;
    let order = &creates(&s)[0];
    assert_eq!(order.node, "remote");
    assert_eq!(order.params["source"]["instance_id"], default);
    assert_eq!(
        order.params["source"]["replica"]["generation"],
        replica.to_string()
    );
    let name = reserved(&task["id"]).await.unwrap();
    let copy = copy_live(project, &name).await;
    assert_eq!(copy.node, "remote");
    let routes = db::routes::for_instance(copy.id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(
        (
            routes[0].domain.clone(),
            routes[0].publication.as_str(),
            routes[0].node.as_str()
        ),
        (format!("{name}.orbit"), "private", "remote")
    );
}

// The Conn Server refuses a task's model or effort on its first turn (`docs/api/task/start.mdx`):
// the task keeps `turn_failed`, its Instance and its pending turn, and only the exact coded
// refusal with a safe text names its cause in the attention message.

/// Fixed Conn Server text for a model refusal (`conn-mcp` `task_refusal.rs`).
const MODEL_REFUSAL: &str = "The Conn Server cannot run the task's model on its provider instance. Choose a model the instance lists as available.";
/// Fixed Conn Server text for an effort refusal.
const EFFORT_REFUSAL: &str = "The Conn Server does not accept the task's reasoning effort for its model. Choose an effort the model lists as available.";
/// A synthetic private marker in the Conn Server's legacy message and in malformed refusals. No
/// task surface or record ever holds it.
const PRIVATE: &str = "orbit-private-7d2a4";
/// The attention message of any other failed first turn.
const GENERIC: &str = "Conn did not acknowledge the agent prompt. Use task:start to retry it.";

/// A refused tool result as the Conn Server serializes it: the legacy `code` and `message`, and
/// `task_refusal` when given.
fn conn_failure(task_refusal: Option<Value>) -> Value {
    let mut failure = json!({
        "_tag": "OrchestratorMcpFailure",
        "code": "invalid_request",
        "message": format!("Model {PRIVATE} is not available on instance codex-{PRIVATE}."),
    });
    if let Some(marker) = task_refusal {
        failure["task_refusal"] = marker;
    }
    json!({"content": [{"type": "text", "text": failure.to_string()}], "isError": true})
}

fn conn_refused(code: &str, message: &str) -> Value {
    conn_failure(Some(json!({"code": code, "message": message})))
}

async fn conn_server(state: &Arc<ConnMcpState>) -> (String, tokio::task::JoinHandle<()>) {
    let router = Router::new()
        .route("/mcp", post(conn_mcp_handler))
        .with_state(Arc::clone(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (origin, server)
}

/// A Hub whose node answers `task:turn` with the real relay against `origin`, and answers the
/// relay's error unchanged as the agent's call server does.
fn relay_app(origin: String) -> Application {
    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();
    crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay);
        let rt = runtime.clone();
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(orbit_proto::ActionError::from)?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// The `task.updated` events of `task` committed since the last call, as clients receive them.
async fn task_updates(app: &Application, task: i64) -> Vec<Value> {
    let state = app.resolve::<crate::AppState>().await;
    let events = Mutex::new(Vec::new());
    crate::realtime::drain(&state, |subject, payload| {
        if subject.ends_with(".events.task.updated") {
            let event: Value = serde_json::from_slice(&payload).unwrap();
            assert!(!event.to_string().contains(PRIVATE), "{event}");
            if event["id"] == task {
                events.lock().unwrap().push(event);
            }
        }
        async { true }
    })
    .await;
    events.into_inner().unwrap()
}

/// The attention messages of `task`'s `task.updated` events since the last call.
async fn attention_events(app: &Application, task: i64) -> Vec<Value> {
    task_updates(app, task)
        .await
        .into_iter()
        .map(|event| event["data"]["attention"]["message"].clone())
        .collect()
}

/// Starts `task` and waits for its `tasks.provision`, which succeeds whether or not Conn takes the turn.
async fn start_turn(app: &Application, s: &TestState, task: &Value) {
    let (status, started) = start(s, task).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    let op = lifecycle_done(app, &started["data"], "tasks.provision").await;
    assert_eq!(op.status, orbit_extension::OperationStatus::Succeeded);
}

/// Checks the same attention on `task:show`, `task:list` and the implementer agent, and that no
/// response or record holds [`PRIVATE`].
async fn assert_attention(s: &TestState, task: i64, message: Option<&str>, agent: &str) -> Value {
    let shown = show(s, &json!(task)).await;
    let (status, listed) = call(s, Method::GET, T, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let listed = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == task)
        .cloned()
        .unwrap();
    let (status, agents) = call(s, Method::GET, &format!("{T}/{task}/agents"), None).await;
    assert_eq!(status, StatusCode::OK, "{agents}");
    for view in [&shown, &listed] {
        match message {
            Some(message) => {
                assert_eq!(view["needs_attention"], true, "{view}");
                assert_eq!(view["attention"]["reason"], "turn_failed", "{view}");
                assert_eq!(view["attention"]["message"], message, "{view}");
            }
            None => {
                assert_eq!(view["needs_attention"], false, "{view}");
                assert!(view["attention"].is_null(), "{view}");
            }
        }
    }
    assert_eq!(agents["data"][0]["state"], agent, "{agents}");
    let records = db::sql(
        "SELECT COALESCE((SELECT GROUP_CONCAT(COALESCE(params, '') || COALESCE(result, '') || COALESCE(error, ''), ' ') FROM operations), '')
            || COALESCE((SELECT GROUP_CONCAT(state, ' ') FROM task_workflows), '')
            || COALESCE((SELECT GROUP_CONCAT(COALESCE(attention_message, ''), ' ') FROM tasks), '')",
    )
    .unwrap()
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap();
    for surface in [
        shown.to_string(),
        listed.to_string(),
        agents.to_string(),
        records,
    ] {
        assert!(!surface.contains(PRIVATE), "{surface}");
    }
    shown
}

async fn task_instance_of(task: i64) -> i64 {
    db::sql("SELECT instance_id FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// A launch the Conn Server refuses for the task's model makes no thread and sends no prompt. The
/// task shows `model_refused` and the Conn Server's text on show, list and `task.updated`, keeps its
/// Instance and pending turn, and `task:start` resends that turn once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_launch_shows_the_conn_server_model_refusal_and_start_resends_the_turn() {
    let conn_state = Arc::new(ConnMcpState::default());
    let (origin, server) = conn_server(&conn_state).await;
    let app = relay_app(origin);

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let created = interactive_todo(&s, project, json!({})).await;
        let task_id = created["id"].as_i64().unwrap();
        let instance_id =
            seed_mac_task_instance(project, task_id, &format!("task-{task_id}-model")).await;

        conn_state
            .refuse_launches
            .lock()
            .unwrap()
            .push_back(conn_refused("model_refused", MODEL_REFUSAL));
        task_updates(&app, task_id).await;
        start_turn(&app, &s, &created).await;

        let expected = format!("model_refused {MODEL_REFUSAL}");
        let refused = assert_attention(&s, task_id, Some(&expected), "failed").await;
        let messages = attention_events(&app, task_id).await;
        assert_eq!(messages.last(), Some(&json!(expected)), "{messages:?}");
        assert!(!messages.contains(&json!(GENERIC)), "{messages:?}");
        assert_eq!(refused["interactive"]["phase"], "dispatch_failed");
        assert!(refused["interactive"]["agent"]["thread_id"].is_null());
        let pending = refused["interactive"]["pending_request_id"]
            .as_str()
            .expect("the refused turn stays pending")
            .to_owned();
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 0);
        assert!(conn_state.sends.lock().unwrap().is_empty());
        assert_eq!(task_instance_of(task_id).await, instance_id);

        // `task:start` resends the same turn on the same Instance; the acknowledgement clears it.
        start_turn(&app, &s, &created).await;
        let accepted = assert_attention(&s, task_id, None, "working").await;
        let messages = attention_events(&app, task_id).await;
        assert_eq!(messages.last(), Some(&Value::Null), "{messages:?}");
        assert_eq!(accepted["interactive"]["agent"]["thread_id"], "thread-1");
        assert!(accepted["interactive"]["pending_request_id"].is_null());
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert!(
            conn_state
                .launched_by_request
                .lock()
                .unwrap()
                .contains_key(&pending)
        );
        assert!(conn_state.by_request.lock().unwrap().contains_key(&pending));
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);
        assert_eq!(task_instance_of(task_id).await, instance_id);

        // The accepted turn ends as before.
        let run = conn_state.sends.lock().unwrap()[0].1.clone();
        finish(
            instance_id as u64,
            "ev-model-done",
            "thread-1",
            run,
            delivery_receipt(COMMIT_1),
        )
        .await;
        let idle = assert_attention(&s, task_id, None, "idle").await;
        assert_eq!(idle["interactive"]["phase"], "idle");
        assert_eq!(idle["interactive"]["candidate_commit"], COMMIT_1);
    })
    .await;
    server.abort();
}

/// A first queued prompt the Conn Server refuses for the task's effort starts no run and can leave
/// the launched thread idle. The task shows `effort_refused` and the text. A resend whose
/// acknowledgement is lost keeps the automated task working without flagging `turn_failed` while
/// its `turn_dispatch` retry waits (storing the generic message for exhaustion), and the next one
/// reuses the same thread and run without delivering the prompt twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_first_send_shows_the_conn_server_effort_refusal_and_never_duplicates_the_prompt()
{
    let conn_state = Arc::new(ConnMcpState::default());
    let (origin, server) = conn_server(&conn_state).await;
    let app = relay_app(origin);

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let auto = todo(&s, project, json!({})).await;
        let task_id = auto["id"].as_i64().unwrap();
        let instance_id =
            seed_mac_task_instance(project, task_id, &format!("task-{task_id}-effort")).await;

        conn_state
            .refuse_sends
            .lock()
            .unwrap()
            .push_back(conn_refused("effort_refused", EFFORT_REFUSAL));
        task_updates(&app, task_id).await;
        start_turn(&app, &s, &auto).await;

        let expected = format!("effort_refused {EFFORT_REFUSAL}");
        assert_attention(&s, task_id, Some(&expected), "failed").await;
        let messages = attention_events(&app, task_id).await;
        assert_eq!(messages.last(), Some(&json!(expected)), "{messages:?}");
        // The thread exists and stays idle: Conn accepted no run.
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert!(conn_state.sends.lock().unwrap().is_empty());
        assert!(conn_state.by_request.lock().unwrap().is_empty());
        assert_eq!(task_instance_of(task_id).await, instance_id);

        // Conn takes the resent prompt but its acknowledgement is lost: the automated turn keeps
        // working without flagging `turn_failed` while `turn_dispatch` retries wait, saving the
        // generic diagnostic in its workflow for exhaustion.
        conn_state.drop_send_replies.store(1, Ordering::SeqCst);
        start_turn(&app, &s, &auto).await;
        assert_attention(&s, task_id, None, "working").await;
        let messages = attention_events(&app, task_id).await;
        assert_eq!(messages.last(), Some(&Value::Null), "{messages:?}");
        let workflow_state: String = db::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
            .unwrap()
            .bind(task_id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(workflow_state.contains(GENERIC), "{workflow_state}");
        let retries: i64 = db::sql(
            "SELECT COUNT(*) FROM task_retries WHERE task_id = ?1 AND kind = 'turn_dispatch'",
        )
        .unwrap()
        .bind(task_id)
        .scalar()
        .await
        .unwrap()
        .unwrap();
        assert_eq!(retries, 1);
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);

        // The next resend reuses the thread and the run; nothing is delivered again.
        start_turn(&app, &s, &auto).await;
        assert_attention(&s, task_id, None, "working").await;
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);
        assert_eq!(conn_state.launched_by_request.lock().unwrap().len(), 1);
        assert_eq!(task_instance_of(task_id).await, instance_id);
    })
    .await;
    server.abort();
}

/// Old Conn Servers, the generic `invalid_request` code alone and every malformed or unbounded
/// refusal keep the generic message through the real relay; a 512-byte multibyte refusal is shown
/// unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmarked_or_malformed_conn_refusals_keep_the_generic_turn_failure() {
    let conn_state = Arc::new(ConnMcpState::default());
    let (origin, server) = conn_server(&conn_state).await;
    let app = relay_app(origin);

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let created = interactive_todo(&s, project, json!({})).await;
        let task_id = created["id"].as_i64().unwrap();
        seed_mac_task_instance(project, task_id, &format!("task-{task_id}-generic")).await;

        let over = format!("{}é", "a".repeat(511));
        assert_eq!(over.len(), 513);
        for refused in [
            // An old Conn Server: the legacy code and message alone.
            conn_failure(None),
            conn_refused("invalid_request", MODEL_REFUSAL),
            conn_refused("tasks.model_refused", MODEL_REFUSAL),
            conn_refused("model_refused", &over),
            conn_refused("model_refused", ""),
            conn_refused("model_refused", &format!("{MODEL_REFUSAL}\n{PRIVATE}")),
            conn_refused(
                "effort_refused",
                &format!("{EFFORT_REFUSAL}\u{1b}{PRIVATE}"),
            ),
            conn_failure(Some(
                json!({"code": "model_refused", "message": MODEL_REFUSAL, "detail": PRIVATE}),
            )),
            conn_failure(Some(json!({"code": "model_refused"}))),
        ] {
            conn_state
                .refuse_launches
                .lock()
                .unwrap()
                .push_back(refused.clone());
            start_turn(&app, &s, &created).await;
            assert_attention(&s, task_id, Some(GENERIC), "failed").await;
            assert_eq!(conn_state.launches.load(Ordering::SeqCst), 0, "{refused}");
        }

        let at_bound = format!("{}é", "a".repeat(510));
        assert_eq!(at_bound.len(), 512);
        conn_state
            .refuse_launches
            .lock()
            .unwrap()
            .push_back(conn_refused("effort_refused", &at_bound));
        start_turn(&app, &s, &created).await;
        assert_attention(
            &s,
            task_id,
            Some(&format!("effort_refused {at_bound}")),
            "failed",
        )
        .await;

        start_turn(&app, &s, &created).await;
        assert_attention(&s, task_id, None, "working").await;
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        assert_eq!(conn_state.sends.lock().unwrap().len(), 1);
    })
    .await;
    server.abort();
}

/// The Hub checks the coded refusal again: only the exact RPC code, `: ` and a safe text of at
/// most 512 bytes names the cause. An old agent's generic refusal, a prefixed or unspaced code and
/// a long, blank or multiline text keep the generic message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hub_checks_the_coded_refusal_again() {
    let at_bound = format!("{}ü", "b".repeat(510));
    let answers: Arc<Mutex<VecDeque<Result<Value, String>>>> = Arc::new(Mutex::new(
        [
            "conn.prompt_refused: Conn refused conn_thread_launch".to_owned(),
            format!("conn.unavailable: tasks.model_refused: {PRIVATE}"),
            format!("tasks.model_refused:{PRIVATE}"),
            format!("tasks.model_refused {PRIVATE}"),
            format!("model_refused {PRIVATE}"),
            format!("tasks.model_refused: {PRIVATE}{}", "c".repeat(512)),
            "tasks.model_refused:  \t ".to_owned(),
            format!("tasks.effort_refused: {PRIVATE}\nmore"),
            format!("tasks.effort_refused: {PRIVATE}\u{2028}"),
            format!("tasks.effort_refused: {at_bound}"),
        ]
        .into_iter()
        .map(Err)
        .chain([Ok(
            json!({"thread_id": "thread-9", "run_id": "run:thread-9:1"}),
        )])
        .collect(),
    ));
    let queued = Arc::clone(&answers);
    let app = crate::app::testing_mcp_with(move |state| {
        let answers = Arc::clone(&queued);
        let agent = Agent::new(move |kind, _| match kind {
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => answers
                .lock()
                .unwrap()
                .pop_front()
                .expect("an answer")
                .map_err(orbit_proto::ActionError::from),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let auto = todo(&s, project, json!({})).await;
        let task_id = auto["id"].as_i64().unwrap();
        seed_mac_task_instance(project, task_id, &format!("task-{task_id}-coded")).await;

        while answers.lock().unwrap().len() > 2 {
            start_turn(&app, &s, &auto).await;
            assert_attention(&s, task_id, None, "working").await;
            let workflow_state: String =
                db::sql("SELECT state FROM task_workflows WHERE task_id = ?1")
                    .unwrap()
                    .bind(task_id)
                    .scalar()
                    .await
                    .unwrap()
                    .unwrap();
            assert!(workflow_state.contains(GENERIC), "{workflow_state}");
        }
        start_turn(&app, &s, &auto).await;
        assert_attention(
            &s,
            task_id,
            Some(&format!("effort_refused {at_bound}")),
            "failed",
        )
        .await;
        start_turn(&app, &s, &auto).await;
        assert_attention(&s, task_id, None, "working").await;
    })
    .await;
}

struct TempGitRepo {
    path: std::path::PathBuf,
}

impl TempGitRepo {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("orbit-319-recovery-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        let repo = Self { path };
        repo.git(&["init", "-q", "-b", "main"]);
        repo.git(&["config", "user.name", "Orbit Test"]);
        repo.git(&["config", "user.email", "test@orbit.local"]);
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(&self.path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn write_file(&self, rel: &str, content: &str) {
        std::fs::write(self.path.join(rel), content).unwrap();
    }

    fn remove_file(&self, rel: &str) {
        let _ = std::fs::remove_file(self.path.join(rel));
    }
}

impl Drop for TempGitRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct LocalGitSteps {
    repo: std::path::PathBuf,
    commands_run: Arc<AtomicUsize>,
}

impl orbit_agent::task_check::Steps for LocalGitSteps {
    fn resolve(&self, _application: &str) -> Result<(String, String), orbit_proto::ActionError> {
        let canonical = self
            .repo
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        Ok((canonical.clone(), canonical))
    }

    fn read(&self) -> Result<orbit_agent::task_check::Checkout, orbit_proto::ActionError> {
        let out = std::process::Command::new("git")
            .current_dir(&self.repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "status",
                "--porcelain=v2",
                "--branch",
                "-z",
                "--untracked-files=all",
                "--ignore-submodules=none",
                "--no-renames",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "git status failed");
        let mut checkout = orbit_agent::task_check::Checkout::default();
        for entry in out.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let text = String::from_utf8_lossy(entry);
            if let Some(oid) = text.strip_prefix("# branch.oid ") {
                if oid != "(initial)" {
                    checkout.head = Some(oid.to_owned());
                }
            } else if let Some(head) = text.strip_prefix("# branch.head ") {
                if head != "(detached)" {
                    checkout.branch = Some(head.to_owned());
                }
            } else if !text.starts_with("# ") {
                checkout.changed += 1;
                if let Some(path) = text.strip_prefix("? ") {
                    checkout.paths.push(format!("untracked: {path}"));
                } else {
                    let path = text.rsplit(' ').next().unwrap_or(&text);
                    checkout.paths.push(format!("modified: {path}"));
                }
            }
        }
        Ok(checkout)
    }

    fn merged(
        &self,
        round: &orbit_proto::instance_check::MergeRound,
        candidate: &orbit_proto::instance_check::Commit,
    ) -> Result<bool, orbit_proto::ActionError> {
        for ancestor in [round.head.as_str(), round.base.as_str()] {
            let status = std::process::Command::new("git")
                .current_dir(&self.repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["merge-base", "--is-ancestor", ancestor, candidate.as_str()])
                .status()
                .unwrap();
            if !status.success() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn run(
        &self,
        _folder: &str,
        _command: &str,
        _timeout: std::time::Duration,
    ) -> Result<(i64, Vec<u8>), orbit_proto::ActionError> {
        self.commands_run.fetch_add(1, Ordering::SeqCst);
        Ok((0, b"ok\n".to_vec()))
    }
}

/// End-to-end Hub HTTP + MCP + real `orbit_agent::task_check::check` proof for opt-in recovery
/// of a verified clean commit on the task branch after initial interactive `dispatch_failed`:
/// - reproduces `dispatch_failed` (`turns=0`, no thread/run/candidate), confirms startup reconcile
///   does not redispatch and normal Finish refuses `tasks.dispatch_unacknowledged`;
/// - proves real Git checkout refusals (dirty tracked, untracked, wrong branch, detached HEAD,
///   stale HEAD, non-ancestor orphan) without running project commands or mutating state;
/// - proves opt-in recovery with `Idempotency-Key`, replay/conflict, MCP/HTTP retries, ignored
///   delayed Conn observations, zero synthetic delivery handoffs, and normal `tasks.check` ->
///   independent Reviewer -> `waiting_for_review` handoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_mac_task_recovers_verified_commit_after_initial_dispatch_failed_via_http_and_mcp()
 {
    let repo = TempGitRepo::new();
    repo.write_file("README.md", "base\n");
    repo.git(&["add", "README.md"]);
    repo.git(&["commit", "-q", "-m", "initial base"]);
    let base_sha = repo.git(&["rev-parse", "HEAD"]);

    // Prepare an unrelated orphan commit to verify real ancestry refusal.
    repo.git(&["checkout", "-q", "--orphan", "unrelated-orphan"]);
    repo.git(&["rm", "-rf", "-q", "."]);
    repo.write_file("orphan.txt", "unrelated\n");
    repo.git(&["add", "orphan.txt"]);
    repo.git(&["commit", "-q", "-m", "unrelated orphan"]);
    let orphan_sha = repo.git(&["rev-parse", "HEAD"]);
    repo.git(&["checkout", "-q", "main"]);

    let conn_state = Arc::new(ConnMcpState::default());
    let (origin, server) = conn_server(&conn_state).await;
    let relay = Arc::new(Relay::new(LocalConn(origin), "/srv/workspace").unwrap());
    let runtime = tokio::runtime::Handle::current();

    let recorded_checks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let commands_run = Arc::new(AtomicUsize::new(0));

    let repo_path = repo.path.clone();
    let checks_agent = Arc::clone(&recorded_checks);
    let commands_agent = Arc::clone(&commands_run);

    let app = crate::app::testing_mcp_with(move |state| {
        let relay = Arc::clone(&relay);
        let rt = runtime.clone();
        let repo_path = repo_path.clone();
        let checks_agent = Arc::clone(&checks_agent);
        let commands_agent = Arc::clone(&commands_agent);
        let agent = Agent::new(move |kind, params| match kind {
            rpc::kind::TASK_REVIEW_READY => Ok(json!(true)),
            rpc::kind::TASK_TURN => {
                let call: TaskTurn = serde_json::from_value(params.clone()).unwrap();
                let relay = Arc::clone(&relay);
                let rt = rt.clone();
                let reply = std::thread::spawn(move || rt.block_on(relay.task_turn(call)))
                    .join()
                    .unwrap()
                    .map_err(orbit_proto::ActionError::from)?;
                Ok(serde_json::to_value(reply).unwrap())
            }
            rpc::kind::TASK_RECEIPT => Ok(crate::api::tests::receipt_answer(params)),
            action::INSTANCE_CHECK => {
                let order: orbit_proto::instance_check::Check =
                    serde_json::from_value(params.clone()).unwrap();
                checks_agent.lock().unwrap().push(params.clone());
                let steps = LocalGitSteps {
                    repo: repo_path.clone(),
                    commands_run: Arc::clone(&commands_agent),
                };
                let checked = orbit_agent::task_check::check(&steps, &order)?;
                Ok(serde_json::to_value(checked).unwrap())
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });

    app.scope(async || {
        let (s, project) = ready(&app).await;
        branch_from_main().await;
        node(&s, MAC, "macos", true).await;
        let (status, body) = set_project_runner(&s, runner(MAC, TEMPLATE)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        set_task_check(&s, Some("swift test")).await;

        let created = interactive_todo(&s, project, json!({})).await;
        let task_id = created["id"].as_i64().unwrap();
        let branch = format!("task-{task_id}-recover");
        let instance_id = seed_mac_task_instance(project, task_id, &branch).await;

        // Create the verified clean commit on the exact reserved task branch.
        repo.git(&["checkout", "-q", "-b", &branch, &base_sha]);
        repo.write_file("fix.txt", "verified operator fix\n");
        repo.git(&["add", "fix.txt"]);
        repo.git(&["commit", "-q", "-m", "verified fix"]);
        let approved_sha = repo.git(&["rev-parse", "HEAD"]);

        // 1. Reproduce initial interactive `dispatch_failed` with zero accepted turns.
        conn_state
            .refuse_launches
            .lock()
            .unwrap()
            .push_back(conn_failure(None));
        start_turn(&app, &s, &created).await;
        let failed = show(&s, &json!(task_id)).await;
        assert_eq!(failed["interactive"]["phase"], "dispatch_failed", "{failed}");
        assert_eq!(failed["interactive"]["turns"], 0);
        assert!(failed["interactive"]["last_run_id"].is_null());
        assert!(failed["interactive"]["candidate_commit"].is_null());
        assert_eq!(failed["interactive"]["agent"]["state"], "failed");
        assert!(failed["interactive"]["agent"]["thread_id"].is_null());
        let pending_req = failed["interactive"]["pending_request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 0);

        // 2. Startup reconciliation must NOT redispatch the failed initial prompt.
        crate::extensions::reconcile_runtime("tasks").await;
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 0);
        assert_eq!(
            show(&s, &json!(task_id)).await["interactive"]["phase"],
            "dispatch_failed"
        );

        // 3. MCP tools/list exposes opt-in recovery inputs on `task-finish`.
        let list_res = s
            .app
            .request(Method::POST, "/mcp")
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
            .await;
        assert_eq!(list_res.status(), StatusCode::OK);
        let tools_reply: Value = serde_json::from_str(&list_res.text()).unwrap();
        let finish_tool = tools_reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "task-finish")
            .expect("task-finish MCP tool");
        assert!(finish_tool["inputSchema"]["properties"]["candidate_commit"].is_object());
        assert!(finish_tool["inputSchema"]["properties"]["pending_request_id"].is_object());

        // 4. Normal Finish (empty HTTP, `{}` HTTP, MCP without recovery fields) keeps refusing.
        let (st, body) = call(&s, Method::POST, &format!("{T}/{task_id}/finish"), None).await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "tasks.dispatch_unacknowledged");
        let (st, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "tasks.dispatch_unacknowledged");
        let (refused, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
        assert!(is_err && refused["error"]["code"] == "tasks.dispatch_unacknowledged", "{refused}");

        // 5. Malformed / unpaired / non-object recovery payloads return 422.
        for bad in [
            json!([]),
            json!({"candidate_commit": approved_sha}),
            json!({"pending_request_id": pending_req}),
            json!({"candidate_commit": null, "pending_request_id": pending_req}),
            json!({"candidate_commit": approved_sha, "pending_request_id": pending_req, "extra": 1}),
        ] {
            let (st, body) =
                call(&s, Method::POST, &format!("{T}/{task_id}/finish"), Some(bad)).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(code(&body), "validation_failed");
        }

        // 6. Missing `starting_commit` baseline refuses before touching the agent.
        let recover_body = json!({
            "candidate_commit": approved_sha,
            "pending_request_id": pending_req,
        });
        let (st, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "tasks.instance_unavailable");

        // Record `starting_commit = base_sha` on the task instance.
        db::sql("UPDATE instances SET starting_commit = ?2 WHERE id = ?1")
            .unwrap()
            .bind(instance_id)
            .bind(&base_sha)
            .statement()
            .await
            .unwrap();

        // Wrong pending_request_id & empty candidate (== base_sha) refuse cleanly.
        let (st, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(json!({"candidate_commit": approved_sha, "pending_request_id": Uuid::new_v4()})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "tasks.pending_request_mismatch");

        let (st, body) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(json!({"candidate_commit": base_sha, "pending_request_id": pending_req})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(code(&body), "tasks.recovery_empty_candidate");

        let leave_receipt = |sha: &str| {
            crate::api::tests::RECEIPTS.lock().unwrap()
                .insert((instance_id as u64, pending_req.clone()), delivery_receipt(sha));
        };
        leave_receipt(&approved_sha);
        // 7. Real Git checkout refusals via real `orbit_agent::task_check::check`.
        let expect_checkout_refusal = |label: &str, op: orbit_extension::OperationFacts| {
            assert_eq!(
                op.status,
                orbit_extension::OperationStatus::Failed,
                "{label}: expected failed tasks.finish"
            );
            assert_eq!(
                op.error_code.as_deref(),
                Some("tasks.recovery_checkout_mismatch"),
                "{label}: {op:?}"
            );
            op.error.unwrap_or_default()
        };

        // 7a. Dirty tracked file.
        repo.write_file("fix.txt", "dirty\n");
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "dirty tracked",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("fix.txt"), "{msg}");
        repo.git(&["checkout", "-q", "--", "fix.txt"]);

        // 7b. Untracked file.
        repo.write_file("scratch.txt", "untracked\n");
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "untracked",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("scratch.txt"), "{msg}");
        repo.remove_file("scratch.txt");

        // 7c. Wrong branch (`main`).
        repo.git(&["checkout", "-q", "main"]);
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "wrong branch",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("expected branch"), "{msg}");

        // 7d. Detached HEAD at `approved_sha`.
        repo.git(&["checkout", "-q", "--detach", &approved_sha]);
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "detached HEAD",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("detached"), "{msg}");

        // 7e. Stale HEAD (`base_sha` on reserved branch while asking for `approved_sha`).
        repo.git(&["checkout", "-q", &branch]);
        repo.git(&["reset", "-q", "--hard", &base_sha]);
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(recover_body.clone()),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "stale HEAD",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("expected HEAD"), "{msg}");

        leave_receipt(&orphan_sha);
        // 7f. Non-ancestor orphan commit on reserved branch.
        repo.git(&["reset", "-q", "--hard", &orphan_sha]);
        let (st, started) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(json!({"candidate_commit": orphan_sha, "pending_request_id": pending_req})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{started}");
        let msg = expect_checkout_refusal(
            "non-ancestor orphan",
            lifecycle_done(&app, &started["data"], "tasks.finish").await,
        );
        super::task_settled(&app, &json!(task_id)).await;
        assert!(msg.contains("starting commit") && msg.contains(&base_sha), "{msg}");

        // After every refusal: zero project commands ran, zero handoffs, zero `tasks.check`, zero launches.
        assert_eq!(commands_run.load(Ordering::SeqCst), 0);
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 0);
        assert_eq!(
            show(&s, &json!(task_id)).await["interactive"]["phase"],
            "dispatch_failed"
        );

        leave_receipt(&approved_sha);
        // 8. Restore clean `approved_sha` on reserved task branch and recover with `Idempotency-Key`.
        repo.git(&["reset", "-q", "--hard", &approved_sha]);
        let checks_before = recorded_checks.lock().unwrap().len();
        // Hold the receipt of the normal `tasks.check` order (`swift test`); the first new
        // `instance.check` verifies the recovery candidate with `command: None`.
        let agent = s.bus.agent().unwrap();
        agent.hold_nth_kind(action::INSTANCE_CHECK, checks_before + 2);
        let finish_res = s
            .app
            .request(Method::POST, format!("{T}/{task_id}/finish"))
            .header("Idempotency-Key", "recover-319-key-1")
            .json(recover_body.clone())
            .await;
        assert_eq!(finish_res.status(), StatusCode::ACCEPTED);
        let finish_body: Value = serde_json::from_str(&finish_res.text()).unwrap();

        // Same Idempotency-Key + same body replays identical Operation; different body returns 409 conflict.
        let replay_res = s
            .app
            .request(Method::POST, format!("{T}/{task_id}/finish"))
            .header("Idempotency-Key", "recover-319-key-1")
            .json(recover_body.clone())
            .await;
        assert_eq!(replay_res.status(), StatusCode::ACCEPTED);
        let replay_body: Value = serde_json::from_str(&replay_res.text()).unwrap();
        assert_eq!(finish_body["data"]["id"], replay_body["data"]["id"]);

        let conflict_res = s
            .app
            .request(Method::POST, format!("{T}/{task_id}/finish"))
            .header("Idempotency-Key", "recover-319-key-1")
            .json(json!({"candidate_commit": orphan_sha, "pending_request_id": pending_req}))
            .await;
        assert_eq!(conflict_res.status(), StatusCode::CONFLICT);
        let conflict_body: Value = serde_json::from_str(&conflict_res.text()).unwrap();
        assert_eq!(code(&conflict_body), "operation.idempotency_conflict");

        // Wait for `tasks.finish` Operation to succeed (normal `tasks.check` receipt is held).
        let finish_op = lifecycle_done(&app, &finish_body["data"], "tasks.finish").await;
        assert_eq!(finish_op.status, orbit_extension::OperationStatus::Succeeded);
        let finish_out = db::get_operation(finish_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(finish_out["candidate_commit"], approved_sha);
        assert_eq!(finish_out["already_finishing"], false);
        let check_op_id = finish_out["check_operation_id"]
            .as_str()
            .expect("tasks.check op started")
            .to_owned();
        agent.wait_for_held_receipt().await;

        // Confirm matching MCP recovery retry & empty HTTP retry both return `already_finishing: true`
        // with the same `check_operation_id`, while mismatched recovery returns 409 `tasks.already_finishing`.
        let (mcp_retry, is_err) = tool(
            &s,
            "task-finish",
            json!({
                "task": task_id,
                "candidate_commit": approved_sha,
                "pending_request_id": pending_req,
            }),
        )
        .await;
        assert!(!is_err, "{mcp_retry}");
        let mcp_op = lifecycle_done(&app, &mcp_retry["operation"], "tasks.finish").await;
        assert_eq!(mcp_op.status, orbit_extension::OperationStatus::Succeeded);
        let mcp_out = db::get_operation(mcp_op.id)
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(mcp_out["already_finishing"], true);
        assert_eq!(mcp_out["check_operation_id"], check_op_id);
        super::task_settled(&app, &json!(task_id)).await;

        let (st, bad_replay) = call(
            &s,
            Method::POST,
            &format!("{T}/{task_id}/finish"),
            Some(json!({"candidate_commit": orphan_sha, "pending_request_id": pending_req})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{bad_replay}");
        assert_eq!(code(&bad_replay), "tasks.already_finishing");

        // Delayed Conn observation arriving while checking is ignored.
        finish(
            instance_id as u64,
            "ev-delayed-old-thread",
            "thread-stale",
            "run:stale:1".into(),
            delivery_receipt(&orphan_sha),
        )
        .await;
        assert_eq!(
            show(&s, &json!(task_id)).await["interactive"]["phase"],
            "finishing"
        );

        // Release `tasks.check` and wait for it to finish and launch the independent Reviewer.
        s.bus.release_held();
        let check_op = lifecycle_done(
            &app,
            &json!({"id": check_op_id, "kind": "tasks.check"}),
            "tasks.check",
        )
        .await;
        assert_eq!(check_op.status, orbit_extension::OperationStatus::Succeeded);

        // Verify exact `instance.check` calls: recovery verification (`command: None`, baseline `merge_round`)
        // followed by normal `tasks.check` (`command: Some("swift test")`, `merge_round: None`).
        let checks = recorded_checks.lock().unwrap().clone();
        assert_eq!(checks.len(), checks_before + 2, "{checks:?}");
        let verify_call = &checks[checks_before];
        assert!(verify_call["command"].is_null(), "{verify_call}");
        assert_eq!(verify_call["branch"], branch);
        assert_eq!(verify_call["merge_round"]["head"], base_sha);
        assert_eq!(verify_call["merge_round"]["base"], base_sha);
        let check_call = &checks[checks_before + 1];
        assert_eq!(check_call["command"], "swift test");
        assert!(check_call["merge_round"].is_null(), "{check_call}");
        assert!(verify_call.get("deliverables").is_none());
        assert_eq!(check_call["objectives"][0]["id"], "tests");
        assert_eq!(commands_run.load(Ordering::SeqCst), 2);

        // Exactly one real objective delivery handoff, even after retries. task moved to `reviewing` with independent Reviewer launched once.
        let delivery_handoffs: i64 =
            db::sql("SELECT COUNT(*) FROM task_handoffs WHERE task_id = ?1 AND kind = 'delivery'")
                .unwrap()
                .bind(task_id)
                .scalar()
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(delivery_handoffs, 1);
        assert_eq!(conn_state.launches.load(Ordering::SeqCst), 1);
        let sends = conn_state.sends.lock().unwrap().clone();
        assert_eq!(sends.len(), 1);
        let (reviewer_thread, reviewer_run, reviewer_prompt) = sends[0].clone();
        assert!(
            reviewer_prompt.contains(&format!("{base_sha}..{approved_sha}")),
            "reviewer prompt missing diff range: {reviewer_prompt}"
        );
        let reviewing = show(&s, &json!(task_id)).await;
        assert_eq!(reviewing["status"], "reviewing");
        assert_eq!(reviewing["interactive"]["turns"], 0);

        // Reviewer approves -> task moves cleanly to `waiting_for_review` with 1 review handoff.
        finish(
            instance_id as u64,
            "ev-review-approve",
            &reviewer_thread,
            reviewer_run,
            approval_receipt(&approved_sha),
        )
        .await;
        let ready_for_pr = show(&s, &json!(task_id)).await;
        assert_eq!(ready_for_pr["status"], "waiting_for_review");
        let review_handoffs: i64 =
            db::sql("SELECT COUNT(*) FROM task_handoffs WHERE task_id = ?1 AND kind = 'review'")
                .unwrap()
                .bind(task_id)
                .scalar()
                .await
                .unwrap()
                .unwrap_or(0);
        assert_eq!(review_handoffs, 1);
    })
    .await;
    server.abort();
}

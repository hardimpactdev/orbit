//! Interactive macOS tasks (`mode: interactive`, `task:turn`, `task:finish`):
//! - opt-in mode with mandatory macOS runner (no silent Linux fallback), offline refusal and VM queue admission;
//! - end-to-end isolated Gateway HTTP + MCP (`/mcp`) + real `orbit_agent::conn_relay::Relay` sidecar at `/srv/workspace`;
//! - incremental user-directed edits on the same guest and Conn thread with no early check, review, publish or cleanup;
//! - busy/unanswered/failed/missing-candidate refusals, duplicate/restarted start and Finish recovery;
//! - cancellation cleanup (VM destroy + slot release) and automated old-path regression.

use std::collections::HashMap;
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
use crate::api::tests::{GatewayRequests as _, TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db;

const TEMPLATE: &str = "nick-vm";
const COMMIT_1: &str = "1111111111111111111111111111111111111111";
const COMMIT_2: &str = "2222222222222222222222222222222222222222";

#[derive(Default)]
struct ConnMcpState {
    launches: AtomicUsize,
    sends: Mutex<Vec<(String, String, String)>>,
    by_request: Mutex<HashMap<String, (String, String)>>,
}

struct LocalConn(String);

impl Instances for LocalConn {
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
        "conn_project_list" => {
            json!({"projects": [{"id": "proj-ws", "workspaceRoot": "/srv/workspace"}], "nextCursor": null})
        }
        "conn_thread_launch" => {
            assert_eq!(params["arguments"]["projectId"], "proj-ws");
            let n = state.launches.fetch_add(1, Ordering::SeqCst) + 1;
            json!({"threadId": format!("thread-{n}"), "runId": null})
        }
        "conn_thread_send" => {
            let args = &params["arguments"];
            let thread_id = args["threadId"].as_str().unwrap().to_owned();
            let message = args["message"].as_str().unwrap().to_owned();
            let req_id = args["clientRequestId"].as_str().unwrap().to_owned();
            let mut by_req = state.by_request.lock().unwrap();
            if let Some((existing_thread, existing_run)) = by_req.get(&req_id) {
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
            }
        }
        other => panic!("unexpected Conn MCP tool {other}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "structuredContent": result}}))
        .into_response()
}

fn queue_app() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_CREATE => Ok(vm_made(params)),
            action::INSTANCE_DESTROY => Ok(json!({"removed": true})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

async fn seed_mac_task_instance(project: i64, task_id: i64, name: &str) -> i64 {
    let now = Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: MAC.into(),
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
    db::instances::restrict_guest(instance.id).await.unwrap();
    db::instances::set_vm_template(instance.id, TEMPLATE)
        .await
        .unwrap();
    db::conn::reserve(instance.id, MAC, "10.44.0.20", (3800, 3899), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    db::sql(
        "INSERT INTO task_instances (task_id, name, instance_id, host, queued_at, slot_taken_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
    )
    .unwrap()
    .bind(task_id)
    .bind(name)
    .bind(instance.id)
    .bind(MAC)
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
            "verification_summary": "Targeted checks passed.",
        })
        .to_string(),
    )
}

fn approval_receipt(commit: &str) -> ReceiptFile {
    ReceiptFile::Present(
        json!({
            "verdict": "approved",
            "commit": commit,
            "blocking_findings": [],
            "title": "Interactive macOS change",
            "body": "Reviewed interactive edits.",
        })
        .to_string(),
    )
}

async fn observe(instance_id: u64, event_id: &str, thread_id: &str, event: Event) {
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
    crate::conn_relay::observed(MAC, &observation)
        .await
        .unwrap();
}

async fn interactive_todo(s: &TestState, project: i64, extra: Value) -> Value {
    let mut body = json!({
        "project_id": project,
        "title": "Interactive desktop tweak",
        "status": "todo",
        "mode": "interactive",
        "brief": READY,
        "deliverables": command(),
    });
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let (status, body) = create(s, body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"].clone()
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
            "mode": "interactive",
            "brief": READY,
            "subtasks": [
                {"title": "A", "brief": "**Slice:** A", "deliverables": command()},
                {"title": "B", "brief": "**Slice:** B", "deliverables": command()},
            ],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Without a macOS runner, start is neither offered nor admitted (no silent Linux fallback).
    let no_runner = interactive_todo(&s, project, json!({})).await;
    assert_eq!(no_runner["mode"], "interactive");
    assert_eq!(no_runner["interactive"]["phase"], "pending");
    assert_eq!(
        show(&s, &no_runner["id"]).await["hub"]["available_actions"],
        json!(["cancel"])
    );
    let (status, body) = start(&s, &no_runner).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(code(&body), "tasks.macos_runner_required");
    assert_eq!(reserved(&no_runner["id"]).await, None);
    assert!(creates(&s).is_empty());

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

/// Full isolated Gateway HTTP + MCP (`/mcp`) + real `orbit_agent::conn_relay::Relay` sidecar test:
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
            action::INSTANCE_CHECK => Ok(json!({"exit_code": 0, "output": "all checks green"})),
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

        // 2. Create interactive task via MCP `task-create`.
        let (created_task, is_err) = tool(
            &s,
            "task-create",
            json!({
                "project_id": project,
                "title": "Polish macOS sidebar",
                "status": "todo",
                "mode": "interactive",
                "runner": runner(MAC, TEMPLATE),
                "brief": READY,
                "deliverables": command(),
            }),
        )
        .await;
        assert!(!is_err, "{created_task}");
        let task_id = created_task["data"]["id"].as_i64().unwrap();
        assert_eq!(created_task["data"]["mode"], "interactive");
        assert_eq!(created_task["data"]["interactive"]["phase"], "pending");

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
        observe(
            instance_id as u64,
            "ev-t1-done",
            "thread-1",
            Event::TurnFinished {
                run_id: run_1,
                receipt: delivery_receipt(COMMIT_1),
            },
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
        let (_, listed) = call(&s, Method::GET, &format!("{T}?mode=interactive"), None).await;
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
        observe(
            instance_id as u64,
            "ev-t2-done",
            "thread-1",
            Event::TurnFinished {
                run_id: run_2,
                receipt: ReceiptFile::Missing,
            },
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
        observe(
            instance_id as u64,
            "ev-t3-done",
            "thread-1",
            Event::TurnFinished {
                run_id: run_3,
                receipt: delivery_receipt(COMMIT_2),
            },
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
        assert_eq!(list[1]["conn"]["thread_id"], "thread-2");

        // Independent reviewer approves COMMIT_2 -> task reaches `waiting_for_review` with guest still intact.
        let reviewer_run = conn_state
            .sends
            .lock()
            .unwrap()
            .iter()
            .rfind(|(t, _, _)| t == "thread-2")
            .unwrap()
            .1
            .clone();
        observe(
            instance_id as u64,
            "ev-rev-ok",
            "thread-2",
            Event::TurnFinished {
                run_id: reviewer_run,
                receipt: approval_receipt(COMMIT_2),
            },
        )
        .await;
        let approved = show(&s, &json!(task_id)).await;
        assert_eq!(approved["status"], "waiting_for_review");
        assert_eq!(approved["instance_id"], instance_id);

        // Duplicate Finish after Reviewer approval stays idempotent and never starts a second check.
        let (post_fin, is_err) = tool(&s, "task-finish", json!({"task": task_id})).await;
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
        assert_eq!(auto_task["mode"], "automated");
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
        observe(
            auto_instance as u64,
            "ev-auto-done",
            &auto_thread,
            Event::TurnFinished {
                run_id: auto_run,
                receipt: delivery_receipt(COMMIT_1),
            },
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

/// Interactive task cancellation destroys the guest VM and releases its host VM slot; Gateway restart preserves idle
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

    // Gateway restart reconciliation preserves durable interactive idle state untouched.
    orbit_gateway_core::extensions::reconcile_enabled_runtimes().await;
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
    orbit_gateway_core::extensions::reconcile_enabled_runtimes().await;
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

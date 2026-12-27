use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::{get, post},
};
use orbit_agent::conn_relay::{Access, Instances, Relay, Session};
use orbit_proto::{
    ask,
    conn::{Chat, Event, Observation, ReceiptFile},
    node_key::{CERTIFY_PATH, Certify, NodeKey},
    rpc::{self, TaskTurn, TaskTurnModel, TaskTurnReply, TaskTurnTarget},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use super::{T, call, create, ready, usage_sample};
use crate::{
    api::tests::{Events, report_chat},
    db,
};

const NODE: &str = "tasks-dev";
const THREAD: &str = "mcp:launch:task";
const RUN: &str = "run:mcp:launch:task:3";
const RECEIPT: &str = r#"{"candidate_commit":"0123456789abcdef0123456789abcdef01234567"}"#;
/// The handoff ID of the test's turn, its Conn request ID.
const HANDOFF: uuid::Uuid = uuid::uuid!("019b2000-0009-7000-8000-000000000001");

struct MockGuest(String);

impl Instances for MockGuest {
    async fn session(&self, id: u64, access: Access) -> Result<Session, String> {
        let scope = match access {
            Access::Observe => "observe",
            Access::Prompt => "prompt",
        };
        Ok(Session::new(
            self.0.clone(),
            Zeroizing::new(format!("{scope}-{id}")),
        ))
    }

    async fn receipt(&self, _: u64, handoff: &str) -> ReceiptFile {
        assert_eq!(handoff, HANDOFF.to_string());
        ReceiptFile::Present(RECEIPT.into())
    }
}

struct Calls(Arc<Relay<MockGuest>>);

impl rpc::Handler for Calls {
    async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        self.0.task_turn(call).await
    }

    async fn task_metrics(&self, call: rpc::TaskMetrics) -> Result<rpc::TaskMetricsReply, String> {
        self.0.task_metrics(call).await
    }

    async fn task_receipt(&self, call: rpc::TaskReceipt) -> Result<ReceiptFile, String> {
        self.0.task_receipt(call).await
    }

    fn process_logs(&self, _: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
        unreachable!()
    }
    fn schedule_logs(&self, _: rpc::ScheduleLogs) -> Result<rpc::ScheduleLogsReply, String> {
        unreachable!()
    }
    fn tool_scan(&self, _: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
        unreachable!()
    }
    fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
        unreachable!()
    }
    fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
        unreachable!()
    }
    fn database_query(&self, _: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
        unreachable!()
    }
}

#[derive(Default)]
struct Metrics {
    sample: AtomicU64,
    reads: AtomicU64,
}

async fn metrics(
    State(metrics): State<Arc<Metrics>>,
    Path((thread, kind)): Path<(String, String)>,
    headers: HeaderMap,
) -> Json<Value> {
    assert_eq!(thread, THREAD);
    assert!(
        headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("Bearer observe-")
    );
    assert_eq!(headers["accept"], "application/json");
    metrics.reads.fetch_add(1, Ordering::SeqCst);
    let sample = metrics.sample.load(Ordering::SeqCst);
    Json(match kind.as_str() {
        "usage" => usage_sample(&thread, sample, (sample == 2).then_some(0.0)),
        "line-diff" => json!({
            "threadId": thread, "turns": sample, "files": 1, "additions": sample * 3, "deletions": 1
        }),
        _ => panic!("unexpected metric {kind}"),
    })
}

type EventWriter = mpsc::UnboundedSender<String>;

async fn events(
    State(opened): State<mpsc::UnboundedSender<(u64, EventWriter)>>,
    headers: HeaderMap,
) -> Response {
    assert_eq!(headers["accept"], "text/event-stream");
    let id = headers["authorization"]
        .to_str()
        .unwrap()
        .strip_prefix("Bearer observe-")
        .unwrap()
        .parse()
        .unwrap();
    let (writer, reader) = mpsc::unbounded_channel();
    opened.send((id, writer)).unwrap();
    let stream = futures::stream::unfold(reader, |mut reader| async move {
        Some((Ok::<_, std::io::Error>(reader.recv().await?), reader))
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn mcp(
    State((prompts, settle)): State<(
        mpsc::UnboundedSender<String>,
        tokio::sync::watch::Receiver<bool>,
    )>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    let bearer = headers["authorization"].to_str().unwrap();
    assert!(bearer.starts_with("Bearer prompt-") || bearer.starts_with("Bearer observe-"));
    if input["method"] == "initialize" {
        return Response::builder()
            .header("mcp-session-id", "test-session")
            .body(Body::empty())
            .unwrap();
    }
    assert_eq!(headers["mcp-session-id"], "test-session");
    if input["method"] == "notifications/initialized" {
        return Response::builder().status(202).body(Body::empty()).unwrap();
    }
    let params = &input["params"];
    let result = match params["name"].as_str().unwrap() {
        "conn_thread_launch" => {
            // The relay launches on the task checkout itself, under Conn Server's id for its root and with no
            // Conn Server project row; an MCP client outside a Conn thread must name a project.
            assert_eq!(params["arguments"]["projectId"], "project:697001a97dde0d09");
            assert_eq!(
                params["arguments"]["workspaceStrategy"],
                json!({"type": "existing_folder", "folderPath": "/srv/workspace"})
            );
            assert!(params["arguments"]["message"].is_null());
            let sent = &params["arguments"]["modelSelection"];
            let mut saved =
                json!({"instanceId": sent["instanceId"], "model": sent["model"], "options": []});
            if let Some(effort) = sent["effort"].as_str() {
                saved["options"] = json!([{"id": "effort", "value": effort}]);
            }
            json!({"threadId":THREAD,"runId":null,"modelSelection":saved})
        }
        // The relay's settle wait, on its read-only session: held until the test settles it.
        "conn_thread_wait" => {
            assert!(bearer.starts_with("Bearer observe-"));
            let args = &params["arguments"];
            assert_eq!(args["threadId"], THREAD);
            assert_eq!(args["untilDelegatedWorkSettled"], true);
            let mut settle = settle.clone();
            settle.wait_for(|settled| *settled).await.unwrap();
            json!({"threadId":THREAD,"timedOut":false,"status":"completed",
                "resultRun":{"runId":RUN,"status":"completed"}})
        }
        "conn_thread_send" => {
            let args = &params["arguments"];
            assert_eq!(args["threadId"], THREAD);
            assert_eq!(args["mode"], "queue");
            prompts
                .send(args["message"].as_str().unwrap().into())
                .unwrap();
            json!({"threadId":THREAD,"runId":RUN,"status":"queued"})
        }
        other => panic!("unexpected Conn tool {other}"),
    };
    use axum::response::IntoResponse as _;
    Json(json!({"jsonrpc":"2.0","id":1,"result":{"isError":false,"structuredContent":result}}))
        .into_response()
}

fn frame(writer: &EventWriter, id: &str, kind: &str, initial: bool, details: Value) {
    let mut event = json!({
        "version":1,"eventId":id,"type":kind,"occurredAt":"2026-12-09T08:00:00Z"
    });
    if kind != "synchronized" {
        event["threadId"] = json!(THREAD);
        event["projectId"] = json!("p");
        event["initial"] = json!(initial);
        event["delegated"] = json!(false);
    }
    event
        .as_object_mut()
        .unwrap()
        .extend(details.as_object().unwrap().clone());
    writer
        .send(format!("id: {id}\nevent: {kind}\ndata: {event}\n\n"))
        .unwrap();
}

async fn task_instance(state: &crate::api::tests::TestState, project: i64, name: &str) -> i64 {
    let (status, task) = create(
        state,
        json!({"project_id":project,"title":name,"brief":"Do the work","objectives":super::command()}),
    )
    .await;
    assert_eq!(status, 201);
    let task = task["data"]["id"].as_i64().unwrap();
    let now = chrono::Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: NODE.into(),
            worker_node: None,
            name: name.into(),
            branch: Some("main".into()),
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
    db::conn::reserve(instance.id, NODE, "127.0.0.1", (11000, 11001), now)
        .await
        .unwrap()
        .unwrap();
    db::conn::set_environment_id(instance.id, &format!("env-{}", instance.id), now)
        .await
        .unwrap();
    db::sql("UPDATE tasks SET status = 'running' WHERE id = ?1")
        .unwrap()
        .bind(task)
        .update()
        .await
        .unwrap();
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(name)
        .bind(instance.id)
        .statement()
        .await
        .unwrap();
    instance.id
}

/// One chat's whole report: `events` are open, or the answered ones when none is.
fn chat(instance: i64, id: &str, open: Vec<Event>) -> Chat {
    let part = |n: usize, event| Observation {
        instance_id: instance.try_into().unwrap(),
        event_id: format!("{id}-{n}"),
        thread_id: THREAD.into(),
        project_id: "p".into(),
        delegated: false,
        occurred_at: chrono::Utc::now(),
        initial: false,
        event,
    };
    let requests = open
        .iter()
        .filter_map(|event| match event {
            Event::Input { request_id, .. } | Event::Approval { request_id, .. } => {
                Some(request_id.clone())
            }
            _ => None,
        })
        .collect();
    Chat {
        ended: Vec::new(),
        now: part(open.len(), Event::Open { requests }),
        open: open
            .into_iter()
            .enumerate()
            .map(|(n, event)| part(n, event))
            .collect(),
    }
}

#[tokio::test]
async fn tasks_conn_observations_and_reads_progress_while_another_task_is_locked() {
    let app = crate::app::testing_mcp();
    tokio::time::timeout(Duration::from_secs(10), app.scope(async || {
        let (s, project) = ready(&app).await;
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], chrono::Utc::now()).await.unwrap();
        crate::conn_relay::answer_chats(&s);
        let mut events = Events::from_now(&s);

        let mut instances = Vec::new();
        for name in ["busy", "free"] {
            let instance = task_instance(&s, project, name).await;
            let task = db::sql("SELECT task_id FROM task_instances WHERE instance_id = ?1")
                .unwrap().bind(instance).scalar::<i64>().await.unwrap().unwrap();
            let agent = db::sql("INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                    environment_id, conversation_id, created_at)
                 VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'test-model', 'high', 'working', 'env', ?2, 'now')
                 RETURNING id")
                .unwrap().bind(task).bind(THREAD).scalar::<i64>().await.unwrap().unwrap();
            db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)").unwrap()
                .bind(task)
                .bind(json!({
                    "work": task,
                    "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_subtask"},
                    "step": {"Agent": {"id": agent, "candidate": null, "nudged": false, "turn": {
                        "Accepted": {"run_id": RUN, "requests": [], "terminal": false}
                    }}},
                }).to_string())
                .statement().await.unwrap();
            instances.push((task, instance));
        }

        let (busy, first) = instances[0];
        let (free, second) = instances[1];
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let lock = host.try_lock("tasks", &busy.to_string()).unwrap();

        let question = || Event::Input { request_id: "question".into(), run_id: Some(RUN.into()) };
        // The busy task's report waits for its lock. The other task's does not.
        let asked_busy = chat(first, "busy-input", vec![question()]);
        let progress = async {
        report_chat(&s, NODE, &chat(second, "free-input", vec![question()])).await.unwrap();
        events.next(|event| event["type"] == "task.updated" && event["id"] == free
            && event["data"]["attention"]["reason"] == "agent_question").await;
        let (status, task) = call(&s, Method::GET, &format!("{T}/{busy}"), None).await;
        assert_eq!(status, StatusCode::OK, "{task}");
        assert_eq!(task["data"]["needs_attention"], false);
        let (status, agents) = call(&s, Method::GET, &format!("{T}/{busy}/agents"), None).await;
        assert_eq!(status, StatusCode::OK, "{agents}");
        assert_eq!(agents["data"][0]["state"], "working");
        drop(lock);
        };
        let (taken, ()) = tokio::join!(report_chat(&s, NODE, &asked_busy), progress);
        taken.unwrap();
        let of_busy = |event: &Value| event["type"] == "task.updated" && event["id"] == busy;
        let asked = events.next(of_busy).await;
        assert_eq!(asked["data"]["attention"]["reason"], "agent_question", "{asked}");
        report_chat(&s, NODE, &chat(first, "busy-clear", Vec::new())).await.unwrap();
        let cleared = events.next(of_busy).await;
        assert!(cleared["data"]["attention"]["reason"].is_null(), "{cleared}");
    })).await.expect("unlocked tasks and read endpoints must make progress under contention");
}

/// The Hub's HTTP address for the agent: it certifies the node, and says that the bus is at `endpoint`.
async fn certifier(state: &crate::AppState, endpoint: String) -> String {
    let context = laravel::context::Context::current().unwrap();
    let state = state.clone();
    let certify = move |Json(request): Json<Certify>| {
        let (context, state, endpoint) = (context.clone(), state.clone(), endpoint.clone());
        async move {
            let work = async move {
                let peer = "10.44.0.42".parse().unwrap();
                let mut certified =
                    orbit_hub_core::bus_link::certify(&state, &request, peer, chrono::Utc::now())
                        .await
                        .unwrap();
                certified.endpoints = vec![endpoint];
                let key = db::hub_key::signing_key().await.unwrap();
                let certified = certified.sign(&key, &request);
                Json(json!({"data": certified}))
            };
            context.scope(work).await
        }
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route(CERTIFY_PATH, post(certify));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

/// The real relay of the Orbit Agent on a real bus. It gets its certificate from the Hub over HTTP, as on a node.
#[tokio::test]
async fn tasks_agent_conn_relay_bridges_the_sidecar_and_reconciles_after_disconnects() {
    let app = crate::app::testing_mcp();
    tokio::time::timeout(Duration::from_secs(30), app.scope(async || {
        let (state, project) = ready(&app).await;

        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now).await.unwrap();
        db::record_seal_key(NODE, "seal").await.unwrap();
        let first = task_instance(&state, project, "first").await;
        let live = crate::live_bus::LiveBus::start(&state).await;
        crate::conn_relay::answer_inventory(&state);
        let (told, mut chats) = mpsc::unbounded_channel();
        state.asks.on(ask::CHAT, move |node, payload| {
            assert_eq!(node, NODE);
            let chat: Chat = serde_json::from_slice(&payload).unwrap();
            told.send(chat).unwrap();
            async { Ok::<_, orbit_hub_core::asks::Failure>(()) }
        });

        let (opened, mut streams) = mpsc::unbounded_channel();
        let (prompts, mut received) = mpsc::unbounded_channel();
        let (settle, settled_rx) = tokio::sync::watch::channel(false);
        let sidecar = Arc::new(Metrics::default());
        sidecar.sample.store(1, Ordering::SeqCst);
        let router = Router::new()
            .route("/api/orbit/events", get(events).with_state(opened))
            .route("/api/orbit/threads/{thread}/{kind}", get(metrics).with_state(sidecar.clone()))
            .route("/mcp", post(mcp).with_state((prompts, settled_rx)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Arc::new(Relay::new(MockGuest(format!("http://{}", listener.local_addr().unwrap())), "/srv/workspace").unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let key = Arc::new(NodeKey::generate().unwrap());
        db::set_node_key(NODE, &key.public()).await.unwrap();
        orbit_hub_core::bus_link::sync(&state).await.unwrap();
        let hub_key = db::hub_key::signing_key().await.unwrap();
        let folder = tempfile::tempdir().unwrap();
        let agent = orbit_agent::bus::Bus::start(orbit_agent::bus::Settings {
            hub_key: orbit_agent::lane::HubKey::new(Some(hub_key.verifying_key().to_bytes())),
            hub_url: certifier(&live.serving(&state), live.endpoint().to_string()).await,
            node: NODE.into(),
            key,
            file: orbit_agent::bus::state_file(folder.path()),
            fleet_root: None,
        }).unwrap();
        let _calls = agent.serve_rpc(Arc::new(Calls(relay.clone())));
        let subscriptions = tokio::spawn(relay.follow(agent.clone()));
        // The newest report of the chat replaces the ones before, so only what it comes to is certain to be told.
        let mut comes_to = async |wanted: &dyn Fn(&Chat) -> bool| loop {
            let chat = chats.recv().await.unwrap();
            assert!(chat.is_valid(), "{chat:?}");
            assert_eq!((chat.now.instance_id, chat.now.thread_id.as_str()), (first as u64, THREAD));
            if wanted(&chat) {
                return chat;
            }
        };

        let (instance, first_stream) = streams.recv().await.unwrap();
        assert_eq!(instance, first as u64);
        frame(&first_stream, "sync-1", "synchronized", false, json!({}));
        let sent = crate::conn_relay::turn(&state, &TaskTurn {
            instance_id: first as u64,
            request_id: HANDOFF,
            target: TaskTurnTarget::New {
                title: "Implementer agent".into(),
                model: TaskTurnModel { instance_id: "codex".into(), model: "test-model".into(), effort: None },
            },
            prompt: "Implement the change".into(),
        }).await.unwrap();
        assert_eq!(sent.thread_id, THREAD);
        assert_eq!(sent.run_id, RUN);
        assert!(received.recv().await.unwrap().contains("Implement the change"));

        let task = db::sql("SELECT task_id FROM task_instances WHERE instance_id = ?1")
            .unwrap().bind(first).scalar::<i64>().await.unwrap().unwrap();
        db::sql("INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state,
                    environment_id, conversation_id, created_at)
                 VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'test-model', 'high', 'working', ?2, ?3, 'now')")
            .unwrap().bind(task).bind(&sent.environment_id).bind(&sent.thread_id).statement().await.unwrap();
        let (status, price) = call(&state, Method::POST, "/api/v1/model-prices", Some(json!({
            "model": "test-model", "effective_from": "2026-01-01T04:00:00+04:00",
            "input": 2, "cached_input": 0.5, "cache_creation": 4, "output": 8
        }))).await;
        assert_eq!(status, StatusCode::CREATED, "{price}");

        // Reads never reach Conn: the agent list and the task answer what the last workflow checkpoint stored (nothing
        // yet), however often, over HTTP and MCP, with no metrics read on the sidecar.
        let agents_path = format!("{T}/{task}/agents");
        for _ in 0..2 {
            let (status, agents) = call(&state, Method::GET, &agents_path, None).await;
            assert_eq!(status, StatusCode::OK, "{agents}");
            assert!(agents["data"][0]["usage"].is_null(), "{agents}");
            assert!(agents["data"][0]["line_diff"].is_null(), "{agents}");
            let (status, task_view) = call(&state, Method::GET, &format!("{T}/{task}"), None).await;
            assert_eq!(status, StatusCode::OK, "{task_view}");
        }
        assert_eq!(sidecar.reads.load(Ordering::SeqCst), 0, "a read pulls no metrics");

        // A checkpoint's pull goes through the relay to the sidecar and back.
        let pulled = crate::conn_relay::metrics(&state, &sent.environment_id, &orbit_proto::rpc::TaskMetrics {
            instance_id: first as u64,
            thread_id: THREAD.into(),
        }).await.unwrap();
        assert_eq!(pulled.line_diff.unwrap().additions, 3);
        assert!(pulled.usage.is_ok());
        assert_eq!(sidecar.reads.load(Ordering::SeqCst), 2);

        // The prompt has returned. Only now does Conn emit turn progress and completion.
        frame(&first_stream, "input-1", "waiting_for_input", false,
            json!({"kind":"input","requestId":"q1","runId":RUN}));
        frame(&first_stream, "clear-1", "input_resolved", false, json!({"requestId":"q1"}));
        frame(&first_stream, "failed-1", "turn_failed", false,
            json!({"runId":"run:previous:2","errorClass":"provider","errorCode":"test"}));
        frame(&first_stream, "approval-1", "waiting_for_input", false,
            json!({"kind":"approval","requestId":"a1","runId":RUN}));
        let asked = comes_to(&|chat| chat.open.iter().any(|part| {
            matches!(&part.event, Event::Approval { request_id, .. } if request_id == "a1")
        })).await;
        assert_eq!(asked.open.len(), 1, "the question was answered: {asked:?}");
        assert!(asked.ended.iter().any(|part| {
            matches!(&part.event, Event::TurnFailed { error_code: Some(code), .. } if code == "test")
        }), "{asked:?}");
        drop(first_stream);

        let (instance, next_stream) = streams.recv().await.unwrap();
        assert_eq!(instance, first as u64);
        frame(&next_stream, "failed-1", "turn_failed", true, json!({"runId":"run:previous:2"}));
        frame(&next_stream, "finished-1", "turn_finished", true, json!({"runId":RUN}));
        frame(&next_stream, "sync-2", "synchronized", false, json!({}));
        let finished = comes_to(&|chat| {
            chat.ended.iter().any(|part| part.event == Event::TurnFinished { run_id: RUN.into() })
        }).await;
        assert!(finished.open.is_empty(), "the approval was answered meanwhile: {finished:?}");
        // The relay asks Conn when the work settles; the Hub then reads the turn's receipt by its handoff ID, over
        // the bus.
        settle.send(true).unwrap();
        comes_to(&|chat| {
            chat.ended.iter().any(|part| part.event == Event::WorkSettled { run_id: RUN.into() })
        }).await;
        let read = crate::conn_relay::receipt(&state, &rpc::TaskReceipt { instance_id: first as u64, handoff: HANDOFF })
            .await
            .unwrap();
        assert_eq!(read, ReceiptFile::Present(RECEIPT.into()));

        // Change the committed inventory without a notice. The agent reads it again when the Hub comes back.
        db::instances::set_power(first, "asleep", chrono::Utc::now()).await.unwrap();
        let second = task_instance(&state, project, "second").await;
        state.bus.close().await;
        orbit_hub_core::bus_link::test_connect(&state, live.endpoint()).await;
        let (instance, _) = streams.recv().await.unwrap();
        assert_eq!(instance, second as u64);
        next_stream.closed().await;

        subscriptions.abort();
        server.abort();
    })).await.expect("the relay and reconnect completed");
}

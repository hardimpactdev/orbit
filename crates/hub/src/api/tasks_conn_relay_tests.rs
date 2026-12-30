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
use futures::StreamExt as _;
use orbit_agent::conn_relay::{Access, Instances, Relay, Session};
use orbit_proto::{
    conn::{self, Event, Observation, ReceiptFile},
    rpc::{self, TaskTurn, TaskTurnModel, TaskTurnReply, TaskTurnTarget},
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use super::{T, call, create, ready, usage_sample};
use crate::{bus::Bus, db};

const NODE: &str = "tasks-dev";
const THREAD: &str = "mcp:launch:task";
const RUN: &str = "run:mcp:launch:task:3";
const RECEIPT: &str = r#"{"candidate_commit":"0123456789abcdef0123456789abcdef01234567"}"#;
/// The handoff ID of the test's turn, its Conn request ID.
const HANDOFF: uuid::Uuid = uuid::uuid!("019b2000-0009-7000-8000-000000000001");

struct MockGuest(String);

impl Instances for MockGuest {
    async fn sync_home_files(
        &self,
        _: u64,
        _: Vec<orbit_proto::instance::AgentHomeFile>,
        _: std::time::Instant,
    ) -> Result<(), String> {
        unreachable!("the turn carries no files")
    }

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
    db::instances::restrict_guest(instance.id, db::instances::RestrictedGuestOwner::Task)
        .await
        .unwrap();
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

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_tasks_conn_observations_and_reads_progress_while_another_task_is_locked() {
    let live = crate::nats_auth::tests::Live::start(&[]).await;
    let nats = live.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        state.bus = Arc::new(Bus::new(nats.clone(), &state.subject_prefix));
    });
    tokio::time::timeout(Duration::from_secs(20), app.scope(async || {
        let (s, project) = ready(&app).await;
        s.bus.setup().await.unwrap();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], chrono::Utc::now()).await.unwrap();
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
        let state = app.resolve::<crate::AppState>().await;
        let _replay = crate::realtime::replay::start(&state).await.unwrap();
        let publisher = laravel::task::spawn(crate::realtime::run((*state).clone()));
        let observer = laravel::task::spawn(async move {
            crate::conn_relay::observations(&state).await.unwrap();
        });
        let mut events = s.nats.subscribe(format!("{}.events.task.updated", s.subject_prefix)).await.unwrap();
        s.nats.flush().await.unwrap();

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

        let stream = async_nats::jetstream::new(s.nats.clone());
        for (instance, event_id, event) in [
            (first, "busy-input", Event::Input { request_id: "question".into(), run_id: Some(RUN.into()) }),
            (first, "busy-clear", Event::Cleared { request_id: "question".into() }),
            (second, "free-input", Event::Input { request_id: "question".into(), run_id: Some(RUN.into()) }),
        ] {
            let observation = Observation {
                instance_id: instance.try_into().unwrap(), event_id: event_id.into(),
                thread_id: THREAD.into(), project_id: "p".into(), delegated: false,
                occurred_at: chrono::Utc::now(), initial: false, event,
            };
            stream.publish(conn::observation_subject(&s.subject_prefix, NODE), serde_json::to_vec(&observation).unwrap().into())
                .await.unwrap().await.unwrap();
        }
        loop {
            let event: Value = serde_json::from_slice(&events.next().await.unwrap().payload).unwrap();
            if event["id"] == free && event["data"]["attention"]["reason"] == "agent_question" {
                break;
            }
        }
        let (status, task) = call(&s, Method::GET, &format!("{T}/{busy}"), None).await;
        assert_eq!(status, StatusCode::OK, "{task}");
        assert_eq!(task["data"]["needs_attention"], false);
        let (status, agents) = call(&s, Method::GET, &format!("{T}/{busy}/agents"), None).await;
        assert_eq!(status, StatusCode::OK, "{agents}");
        assert_eq!(agents["data"][0]["state"], "working");
        drop(lock);

        for reason in [Some("agent_question"), None] {
            loop {
                let event: Value = serde_json::from_slice(&events.next().await.unwrap().payload).unwrap();
                if event["id"] == busy {
                    assert_eq!(event["data"]["attention"]["reason"].as_str(), reason, "{event}");
                    break;
                }
            }
        }
        // Everything so far is acknowledged. What is not comes back only after minutes.
        let relayed = stream.get_stream(orbit_proto::stream::conn_observations(&s.subject_prefix)).await.unwrap();
        let settled = async || loop {
            let hub = relayed.consumer_info(orbit_proto::stream::HUB_CONN).await.unwrap();
            if hub.num_pending == 0 && hub.num_ack_pending == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        settled().await;
        observer.abort();

        // The question was answered and cleared. The Hub restarts, and the agent, which started anew too, tells it once more: over
        // NATS and over the message bus. Nobody asks for attention again.
        let mut restarted = (*app.resolve::<crate::AppState>().await).clone();
        restarted.chats = Arc::default();
        restarted.asks = Default::default();
        crate::conn_relay::answer_chats(&restarted);
        db::set_nats_key(NODE, "synthetic key").await.unwrap();
        let relay = restarted.clone();
        let observer = laravel::task::spawn(async move {
            crate::conn_relay::observations(&relay).await.unwrap();
        });
        let again = Observation {
            instance_id: first.try_into().unwrap(), event_id: "busy-input".into(),
            thread_id: THREAD.into(), project_id: "p".into(), delegated: false,
            occurred_at: chrono::Utc::now(), initial: true,
            event: Event::Input { request_id: "question".into(), run_id: Some(RUN.into()) },
        };
        let payload = serde_json::to_vec(&again).unwrap();
        for _ in 0..2 {
            stream.publish(conn::observation_subject(&s.subject_prefix, NODE), payload.clone().into())
                .await.unwrap().await.unwrap();
            let answer = restarted.asks.test_ask(orbit_proto::ask::CHAT, NODE, payload.clone()).await;
            assert_eq!(answer.unwrap(), "null");
        }
        settled().await;
        let (_, task) = call(&s, Method::GET, &format!("{T}/{busy}"), None).await;
        assert_eq!(task["data"]["needs_attention"], false, "{task}");
        observer.abort();
        publisher.abort();
    })).await.expect("unlocked tasks and read endpoints must make progress under contention");
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_tasks_agent_conn_relay_bridges_the_sidecar_and_reconciles_after_disconnects() {
    let node_key = nkeys::KeyPair::new_user();
    let live = crate::nats_auth::tests::Live::start(&[(NODE, &node_key)]).await;
    let nats = live.hub.clone();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = "alt".into();
        state.bus = Arc::new(Bus::new(nats.clone(), &state.subject_prefix));
    });
    tokio::time::timeout(Duration::from_secs(30), app.scope(async || {
        let (state, project) = ready(&app).await;
        state.bus.setup().await.unwrap();

        let seal = Arc::new(orbit_proto::seal::SealKey::generate());
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now).await.unwrap();
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        // The test's agent knows itself by its node's name, as one from before the identities does.
        db::node_wire::test_legacy(NODE, None).await;
        let first = task_instance(&state, project, "first").await;
        let requests = crate::conn_relay::start(&state).await.unwrap();
        let inventory = laravel::task::spawn(crate::conn_relay::serve(requests));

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

        let (connection, mut connected) = watch::channel((0, false));
        let client = async_nats::ConnectOptions::with_nkey(node_key.seed().unwrap())
            .custom_inbox_prefix(orbit_proto::subject::inbox(NODE))
            .event_callback(move |event| {
                let connection = connection.clone();
                async move { orbit_ai_forwarder::track_connection(&connection, &event); }
            })
            .connect(&live.url).await.unwrap();
        let rpc = {
            let client = client.clone();
            let relay = relay.clone();
            tokio::spawn(async move { rpc::serve(client, "alt", NODE, seal, Arc::new(Calls(relay))).await.unwrap() })
        };
        let subscriptions = tokio::spawn(relay.follow(client.clone(), "alt", NODE, connected.clone()));
        let mut consumer = async_nats::jetstream::new(state.nats.clone())
            .get_stream(orbit_proto::stream::conn_observations("alt")).await.unwrap()
            .create_consumer(async_nats::jetstream::consumer::pull::Config::default()).await.unwrap()
            .messages().await.unwrap();
        macro_rules! observation {
            () => {{
                let message = consumer.next().await.unwrap().unwrap();
                assert_eq!(message.subject.as_str(), conn::observation_subject("alt", NODE));
                serde_json::from_slice::<Observation>(&message.payload).unwrap()
            }};
        }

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
            agent_home_files: Vec::new(),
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

        // Reads never reach Conn: the agent list and the task answer what the last pull stored (nothing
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
            run_id: None,
            base_commit: None,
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
        assert!(matches!(observation!().event, Event::Input { request_id, .. } if request_id == "q1"));
        assert!(matches!(observation!().event, Event::Cleared { request_id } if request_id == "q1"));
        assert!(matches!(observation!().event, Event::TurnFailed { error_code: Some(code), .. } if code == "test"));
        assert!(matches!(observation!().event, Event::Approval { request_id, .. } if request_id == "a1"));
        drop(first_stream);

        let (instance, next_stream) = streams.recv().await.unwrap();
        assert_eq!(instance, first as u64);
        frame(&next_stream, "failed-1", "turn_failed", true, json!({"runId":"run:previous:2"}));
        frame(&next_stream, "finished-1", "turn_finished", true, json!({"runId":RUN}));
        frame(&next_stream, "sync-2", "synchronized", false, json!({}));
        let cleared = observation!();
        assert!(matches!(cleared.event, Event::Cleared { request_id } if request_id == "a1"));
        assert!(cleared.initial);
        let finished = observation!();
        assert_eq!(finished.instance_id, first as u64);
        assert_eq!(finished.thread_id, THREAD);
        assert_eq!(finished.event, Event::TurnFinished {run_id:RUN.into()});
        // The relay asks Conn when the work settles; the Hub then reads the turn's receipt by its handoff ID, over
        // the node's sealed call subject.
        settle.send(true).unwrap();
        let settled = observation!();
        assert_eq!(settled.event, Event::WorkSettled { run_id: RUN.into() });
        let read = crate::conn_relay::receipt(&state, &rpc::TaskReceipt { instance_id: first as u64, handoff: HANDOFF })
            .await
            .unwrap();
        assert_eq!(read, ReceiptFile::Present(RECEIPT.into()));

        // Change the committed inventory without notifying the agent. Its NATS reconnect reads it again.
        db::instances::set_power(first, "asleep", chrono::Utc::now()).await.unwrap();
        let second = task_instance(&state, project, "second").await;
        let before = connected.borrow_and_update().0;
        client.force_reconnect().await.unwrap();
        connected.wait_for(|(generation, online)| *online && *generation > before).await.unwrap();
        let (instance, _) = streams.recv().await.unwrap();
        assert_eq!(instance, second as u64);
        next_stream.closed().await;
        assert!(live.violations().is_empty(), "{:?}", live.violations());

        subscriptions.abort();
        rpc.abort();
        server.abort();
        inventory.abort();
    })).await.expect("the relay and reconnect completed");
}

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::HeaderMap,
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

use super::{create, ready};
use crate::{bus::Bus, db};

const NODE: &str = "tasks-dev";
const THREAD: &str = "mcp:launch:task";
const RUN: &str = "run:mcp:launch:task:3";
const RECEIPT: &str = r#"{"candidate_commit":"0123456789abcdef0123456789abcdef01234567"}"#;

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

    async fn receipt(&self, _: u64, run: &str) -> ReceiptFile {
        assert_eq!(run, RUN);
        ReceiptFile::Present(RECEIPT.into())
    }
}

struct Calls(Arc<Relay<MockGuest>>);

impl rpc::Handler for Calls {
    async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        self.0.task_turn(call).await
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
    State(prompts): State<mpsc::UnboundedSender<String>>,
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
        "conn_project_list" => {
            json!({"projects": [{"id":"p","workspaceRoot":"/srv/workspace"}],"nextCursor":null})
        }
        "conn_thread_launch" => {
            assert_eq!(params["arguments"]["projectId"], "p");
            assert!(params["arguments"]["message"].is_null());
            json!({"threadId":THREAD,"runId":null})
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
        json!({"project_id":project,"title":name,"brief":"Do the work"}),
    )
    .await;
    assert_eq!(status, 201);
    let task = task["data"]["id"].as_i64().unwrap();
    let now = chrono::Utc::now();
    let instance = db::instances::insert(
        &db::instances::NewInstance {
            project_id: project,
            node: NODE.into(),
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
    db::sql("INSERT INTO task_instances VALUES (?1, ?2, ?3)")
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
async fn tasks_agent_conn_relay_bridges_the_sidecar_and_reconciles_after_disconnects() {
    let node_key = nkeys::KeyPair::new_user();
    let Some(live) = crate::nats_auth::tests::Live::start(&[(NODE, &node_key)]).await else {
        return;
    };
    let nats = live.gateway.clone();
    let app = crate::app::testing_mcp_with(move |state| {
        state.nats = nats.clone();
        state.subject_prefix = "omega".into();
        state.bus = Arc::new(Bus::new(nats.clone(), &state.subject_prefix));
    });
    tokio::time::timeout(Duration::from_secs(30), app.scope(async || {
        let (state, project) = ready(&app).await;
        state.bus.setup().await.unwrap();

        let seal = Arc::new(orbit_proto::seal::SealKey::generate());
        let now = chrono::Utc::now();
        db::insert_node(NODE, "10.44.0.42", &["app-dev".into()], now).await.unwrap();
        db::record_seal_key(NODE, &seal.public()).await.unwrap();
        let first = task_instance(&state, project, "first").await;
        let requests = crate::conn_relay::start(&state).await.unwrap();
        let inventory = laravel::task::spawn(crate::conn_relay::serve((*state).clone(), requests));

        let (opened, mut streams) = mpsc::unbounded_channel();
        let (prompts, mut received) = mpsc::unbounded_channel();
        let router = Router::new()
            .route("/api/orbit/events", get(events).with_state(opened))
            .route("/mcp", post(mcp).with_state(prompts));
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
            tokio::spawn(async move { rpc::serve(client, "omega", NODE, seal, Arc::new(Calls(relay))).await.unwrap() })
        };
        let subscriptions = tokio::spawn(relay.follow(client.clone(), "omega", NODE, connected.clone()));
        let mut consumer = async_nats::jetstream::new(state.nats.clone())
            .get_stream(orbit_proto::stream::conn_observations("omega")).await.unwrap()
            .create_consumer(async_nats::jetstream::consumer::pull::Config::default()).await.unwrap()
            .messages().await.unwrap();
        macro_rules! observation {
            () => {{
                let message = consumer.next().await.unwrap().unwrap();
                assert_eq!(message.subject.as_str(), conn::observation_subject("omega", NODE));
                serde_json::from_slice::<Observation>(&message.payload).unwrap()
            }};
        }

        let (instance, first_stream) = streams.recv().await.unwrap();
        assert_eq!(instance, first as u64);
        frame(&first_stream, "sync-1", "synchronized", false, json!({}));
        let sent = crate::conn_relay::turn(&state, &TaskTurn {
            instance_id: first as u64,
            request_id: uuid::Uuid::new_v4(),
            target: TaskTurnTarget::New {
                title: "Implementer agent".into(),
                model: TaskTurnModel { instance_id: "codex".into(), model: "test-model".into(), options: Default::default() },
            },
            prompt: "Implement the change".into(),
        }).await.unwrap();
        assert_eq!(sent.thread_id, THREAD);
        assert_eq!(sent.run_id, RUN);
        assert!(received.recv().await.unwrap().contains("Implement the change"));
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
        assert_eq!(finished.event, Event::TurnFinished {run_id:RUN.into(), receipt:ReceiptFile::Present(RECEIPT.into())});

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

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use orbit_agent::conn_relay::{Access, Instances, OpenRequests, Relay, Session};
use orbit_proto::{
    conn::{Event, Observation, ReceiptFile},
    instance::AgentHomeFile,
    rpc::{TaskTurn, TaskTurnModel, TaskTurnTarget},
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

struct Guest(String);

impl Instances for Guest {
    async fn sync_home_files(
        &self,
        _: u64,
        _: Vec<orbit_proto::instance::AgentHomeFile>,
        _: std::time::Instant,
    ) -> Result<(), String> {
        unreachable!("the turn carries no files")
    }

    async fn session(&self, instance: u64, access: Access) -> Result<Session, String> {
        assert_eq!(instance, 7);
        assert!(matches!(access, Access::Prompt));
        Ok(Session::new(
            self.0.clone(),
            Zeroizing::new("prompt-session".into()),
        ))
    }

    async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        panic!("submission has no receipt yet")
    }
}

async fn mcp(headers: HeaderMap, Json(request): Json<Value>) -> Response {
    assert_eq!(headers["authorization"], "Bearer prompt-session");
    assert_eq!(headers["accept"], "application/json, text/event-stream");
    if request["method"] == "initialize" {
        return Response::builder()
            .header("mcp-session-id", "test-mcp")
            .body(Body::empty())
            .unwrap();
    }
    assert_eq!(headers["mcp-session-id"], "test-mcp");
    if request["method"] == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    assert_eq!(request["params"]["name"], "conn_thread_send");
    let arguments = &request["params"]["arguments"];
    assert_eq!(arguments["threadId"], "review-thread");
    assert_eq!(arguments["mode"], "queue");
    assert!(
        arguments["message"]
            .as_str()
            .unwrap()
            .starts_with("Review this commit")
    );
    let reply = json!({
        "jsonrpc": "2.0", "id": 1,
        "result": {"isError": false, "structuredContent": {
            "threadId": "review-thread", "runId": "run:review-thread:2", "status": "queued"
        }}
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from(format!("event: message\ndata: {reply}\n\n")))
        .unwrap()
}

#[tokio::test]
async fn an_existing_role_thread_accepts_a_prompt_without_waiting_for_a_turn() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::new(
        Guest(format!("http://{}", listener.local_addr().unwrap())),
        "/srv/workspace",
    )
    .unwrap();
    let mock = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(mcp)))
            .await
            .unwrap();
    });
    let accepted = relay
        .task_turn(TaskTurn {
            instance_id: 7,
            request_id: uuid::Uuid::new_v4(),
            target: TaskTurnTarget::Existing {
                thread_id: "review-thread".into(),
            },
            prompt: "Review this commit".into(),
            agent_home_files: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(accepted.thread_id, "review-thread");
    mock.abort();
}

/// A guest that records its calls in order and answers each file sync with `sync`.
struct Synced {
    origin: String,
    sync: Result<(), String>,
    calls: Arc<Mutex<Vec<String>>>,
}

impl Instances for Synced {
    async fn sync_home_files(
        &self,
        instance: u64,
        files: Vec<AgentHomeFile>,
        deadline: std::time::Instant,
    ) -> Result<(), String> {
        assert_eq!(instance, 7);
        assert!(deadline <= std::time::Instant::now() + std::time::Duration::from_secs(45));
        let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
        self.calls.lock().unwrap().push(paths.join(" "));
        self.sync.clone()
    }

    async fn session(&self, _: u64, _: Access) -> Result<Session, String> {
        self.calls.lock().unwrap().push("session".into());
        Ok(Session::new(
            self.origin.clone(),
            Zeroizing::new("prompt-session".into()),
        ))
    }

    async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        panic!("submission has no receipt yet")
    }
}

/// The files are current before Conn is asked. A bad path or a failed sync reaches Conn not at all, and a turn without
/// files syncs nothing.
#[tokio::test]
async fn a_turn_syncs_its_home_files_before_it_opens_a_conn_session() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mock = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(mcp)))
            .await
            .unwrap();
    });
    let send = async |paths: &[&str], sync: Result<(), String>| {
        let calls = Arc::<Mutex<Vec<String>>>::default();
        let guest = Synced {
            origin: origin.clone(),
            sync,
            calls: calls.clone(),
        };
        let answer = Relay::new(guest, "/srv/workspace")
            .unwrap()
            .task_turn(TaskTurn {
                instance_id: 7,
                request_id: uuid::Uuid::new_v4(),
                target: TaskTurnTarget::Existing {
                    thread_id: "review-thread".into(),
                },
                prompt: "Review this commit".into(),
                agent_home_files: paths
                    .iter()
                    .map(|path| AgentHomeFile {
                        path: (*path).into(),
                        content: PRIVATE.into(),
                        executable: false,
                    })
                    .collect(),
            })
            .await
            .map(|reply| reply.thread_id);
        let calls = calls.lock().unwrap().clone();
        (answer, calls)
    };

    let (answer, calls) = send(&[".orbit/a", ".orbit/b/c"], Ok(())).await;
    assert_eq!(answer.unwrap(), "review-thread");
    assert_eq!(calls, [".orbit/a .orbit/b/c", "session"]);

    let (answer, calls) = send(&[], Err("not asked".into())).await;
    assert_eq!(answer.unwrap(), "review-thread");
    assert_eq!(calls, ["session"]);

    for bad in [".ssh/authorized_keys", ".orbit/../x", "/etc/x"] {
        let (answer, calls) = send(&[".orbit/a", bad], Ok(())).await;
        assert_eq!(
            answer.unwrap_err(),
            "tasks.receipt_files_failed: a path is not a plain path under ~/.orbit"
        );
        assert!(calls.is_empty(), "{bad}: {calls:?}");
    }

    let (answer, calls) = send(&[".orbit/a"], Err("disk full".into())).await;
    assert_eq!(answer.unwrap_err(), "tasks.receipt_files_failed: disk full");
    assert_eq!(calls, [".orbit/a"]);
    mock.abort();
}

// A fake Conn Server for the first turn of a task: it has no project rows, launches the thread on
// the task checkout under the project id the launch names and accepts the first prompt, or refuses either as the Conn Server does
// (`conn-mcp` `transport.rs`: an `OrchestratorMcpFailure` in one JSON text item, with an
// optional `task_refusal`).

/// Fixed Conn Server text for a model refusal (`conn-mcp` `task_refusal.rs`).
const MODEL_TEXT: &str = "The Conn Server cannot run the task's model on its provider instance. Choose a model the instance lists as available.";
/// Fixed Conn Server text for an effort refusal.
const EFFORT_TEXT: &str = "The Conn Server does not accept the task's reasoning effort for its model. Choose an effort the model lists as available.";
/// A synthetic private marker in the prompt, the model and the Conn Server's legacy message. It
/// never reaches the task's error.
const PRIVATE: &str = "orbit-private-5c1e9";

#[derive(Clone)]
enum Reply {
    /// A `tools/call` result.
    Result(Value),
    /// A whole JSON-RPC reply, such as one with `error`.
    Rpc(Value),
    /// An HTTP failure.
    Status(StatusCode),
    /// A JSON body of this many bytes.
    Oversized(usize),
}

struct ConnServer {
    sse: bool,
    launch: std::sync::Mutex<std::collections::VecDeque<Reply>>,
    send: std::sync::Mutex<std::collections::VecDeque<Reply>>,
    /// Each tool call as `(name, arguments)`.
    calls: std::sync::Mutex<Vec<(String, Value)>>,
    /// The client request IDs of prompts Conn accepted: a retried send with one is answered
    /// with its earlier run and delivers nothing again.
    delivered: std::sync::Mutex<Vec<String>>,
    /// A refusal `conn_thread_configure` answers with, when set; else it accepts.
    configure: std::sync::Mutex<Option<Reply>>,
    /// The selection the thread holds, as the last launch or configure saved it.
    saved: std::sync::Mutex<Value>,
    /// An older Conn Server: it stores a neutral `effort` as an unknown key and ignores it.
    old: std::sync::atomic::AtomicBool,
    /// The client request IDs of launches Conn accepted: a retried launch with one replays it and answers with the
    /// thread's selection as it is now, whatever selection the retry asks for.
    launched: std::sync::Mutex<Vec<String>>,
}

impl ConnServer {
    fn new(sse: bool, launch: Vec<Reply>, send: Vec<Reply>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            sse,
            launch: std::sync::Mutex::new(launch.into()),
            send: std::sync::Mutex::new(send.into()),
            calls: Default::default(),
            delivered: Default::default(),
            configure: Default::default(),
            saved: Default::default(),
            old: Default::default(),
            launched: Default::default(),
        })
    }

    /// Saves a selection as the Conn Server does: the `exact` marker is consumed and a neutral
    /// `effort` becomes an option of the driver. An older one keeps the selection as it came.
    fn save(&self, selection: &Value) -> Value {
        let mut saved = selection.clone();
        if !self.old.load(std::sync::atomic::Ordering::SeqCst) {
            if let Some(map) = saved.as_object_mut() {
                map.remove("exact");
            }
            if let Some(effort) = saved.as_object_mut().and_then(|map| map.remove("effort")) {
                saved["options"] = json!([{"id": "driverEffort", "value": effort}]);
            }
        }
        *self.saved.lock().unwrap() = saved.clone();
        saved
    }

    fn names(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .collect()
    }
}

/// The next reply in `queue`; the last one repeats.
fn next(queue: &std::sync::Mutex<std::collections::VecDeque<Reply>>) -> Reply {
    let mut queue = queue.lock().unwrap();
    if queue.len() > 1 {
        queue.pop_front().unwrap()
    } else {
        queue.front().cloned().expect("a reply")
    }
}

async fn conn_server(
    axum::extract::State(conn_server): axum::extract::State<std::sync::Arc<ConnServer>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    assert_eq!(headers["authorization"], "Bearer prompt-session");
    if request["method"] == "initialize" {
        return Response::builder()
            .header("mcp-session-id", "test-mcp")
            .body(Body::empty())
            .unwrap();
    }
    assert_eq!(headers["mcp-session-id"], "test-mcp");
    if request["method"] == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    let name = request["params"]["name"].as_str().unwrap().to_owned();
    let arguments = request["params"]["arguments"].clone();
    conn_server
        .calls
        .lock()
        .unwrap()
        .push((name.clone(), arguments.clone()));
    let reply = match name.as_str() {
        "conn_thread_configure" if arguments.get("modelSelection").is_none() => {
            Reply::Result(success(json!({
                "threadId": arguments["threadId"],
                "modelSelection": conn_server.saved.lock().unwrap().clone()
            })))
        }
        "conn_thread_configure" => match conn_server.configure.lock().unwrap().clone() {
            Some(refusal) => refusal,
            None => {
                conn_server.save(&arguments["modelSelection"]);
                Reply::Result(success(json!({"sequence": 1})))
            }
        },
        "conn_thread_launch" => {
            // As Conn Server does for an MCP client outside a Conn thread: a launch names its project, here the
            // id Conn Server derives from the task checkout, which has no project row; a retry names the same one.
            assert_eq!(arguments["projectId"], "project:697001a97dde0d09");
            assert_eq!(
                arguments["workspaceStrategy"],
                json!({"type": "existing_folder", "folderPath": "/srv/workspace"})
            );
            let id = arguments["clientRequestId"].as_str().unwrap().to_owned();
            if conn_server.launched.lock().unwrap().contains(&id) {
                let Reply::Result(mut result) = launched() else {
                    unreachable!()
                };
                result["structuredContent"]["modelSelection"] =
                    conn_server.saved.lock().unwrap().clone();
                Reply::Result(result)
            } else {
                match next(&conn_server.launch) {
                    Reply::Result(mut result) if result["isError"] == false => {
                        let saved = conn_server.save(&arguments["modelSelection"]);
                        conn_server.launched.lock().unwrap().push(id);
                        result["structuredContent"]["modelSelection"] = saved;
                        Reply::Result(result)
                    }
                    other => other,
                }
            }
        }
        "conn_thread_send" => {
            let reply = next(&conn_server.send);
            let accepted = match &reply {
                Reply::Result(result) => result["isError"] == false,
                // A lost acknowledgement: Conn accepted the prompt, its answer never arrived.
                Reply::Status(status) => status.is_server_error(),
                _ => false,
            };
            let id = arguments["clientRequestId"].as_str().unwrap().to_owned();
            let mut delivered = conn_server.delivered.lock().unwrap();
            if delivered.contains(&id) {
                Reply::Result(sent())
            } else {
                if accepted {
                    delivered.push(id);
                }
                reply
            }
        }
        other => panic!("unexpected tool {other}"),
    };
    let body = match reply {
        Reply::Status(status) => return status.into_response(),
        Reply::Oversized(bytes) => {
            let pad = "x".repeat(bytes);
            return Response::builder()
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"jsonrpc":"2.0","id":1,"pad":"{pad}"}}"#
                )))
                .unwrap();
        }
        Reply::Result(result) => json!({"jsonrpc": "2.0", "id": 1, "result": result}),
        Reply::Rpc(reply) => reply,
    };
    if conn_server.sse {
        let changed = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(format!(
                "event: message\ndata: {changed}\n\nevent: message\ndata: {body}\n\n"
            )))
            .unwrap()
    } else {
        Response::builder()
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }
}

fn success(value: Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value, "isError": false})
}

fn launched() -> Reply {
    Reply::Result(success(
        json!({"threadId": "task-thread", "title": "Task", "status": "idle"}),
    ))
}

fn sent() -> Value {
    success(json!({"threadId": "task-thread", "runId": "run:task-thread:1", "status": "queued"}))
}

/// A refused tool call as the Conn Server serializes it: the legacy `code` and `message`, and
/// `task_refusal` when given.
fn failure(task_refusal: Option<Value>) -> Value {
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

fn refused(code: &str, message: &str) -> Reply {
    Reply::Result(failure(Some(json!({"code": code, "message": message}))))
}

fn model(instance: &str, model: &str, effort: Option<&str>) -> TaskTurnModel {
    TaskTurnModel {
        instance_id: instance.into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
    }
}

fn turn_to(request_id: uuid::Uuid, target: TaskTurnTarget) -> TaskTurn {
    TaskTurn {
        instance_id: 7,
        request_id,
        target,
        prompt: format!("Implement the task. {PRIVATE}"),
        agent_home_files: Vec::new(),
    }
}

fn new_turn_on(model: TaskTurnModel) -> TaskTurn {
    turn_to(
        uuid::Uuid::new_v4(),
        TaskTurnTarget::New {
            title: "Task".into(),
            model,
        },
    )
}

fn new_turn(request_id: uuid::Uuid) -> TaskTurn {
    turn_to(
        request_id,
        TaskTurnTarget::New {
            title: "Task".into(),
            model: model("codex", &format!("gpt-{PRIVATE}"), Some("ultra")),
        },
    )
}

/// Runs `turns` against `conn_server` with one relay.
async fn turns(
    conn_server: &std::sync::Arc<ConnServer>,
    turns: Vec<TaskTurn>,
) -> Vec<Result<orbit_proto::rpc::TaskTurnReply, String>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::new(
        Guest(format!("http://{}", listener.local_addr().unwrap())),
        "/srv/workspace",
    )
    .unwrap();
    let app = Router::new()
        .route("/mcp", post(self::conn_server))
        .with_state(conn_server.clone());
    let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut results = Vec::new();
    for turn in turns {
        let result = relay.task_turn(turn).await;
        if let Err(error) = &result {
            assert!(!error.contains(PRIVATE), "{error}");
        }
        results.push(result);
    }
    mock.abort();
    results
}

/// The first turn's error with a launch answered by `launch` and a send by `send`.
async fn first_turn(sse: bool, launch: Reply, send: Reply) -> (String, Vec<String>) {
    let conn_server = ConnServer::new(sse, vec![launch], vec![send]);
    let [result] = turns(&conn_server, vec![new_turn(uuid::Uuid::new_v4())])
        .await
        .try_into()
        .unwrap();
    (result.unwrap_err(), conn_server.names())
}

const GENERIC_LAUNCH: &str = "conn.prompt_refused: Conn refused conn_thread_launch";
const GENERIC_SEND: &str = "conn.prompt_refused: Conn refused conn_thread_send";
const LAUNCHED: [&str; 1] = ["conn_thread_launch"];
const SENT: [&str; 2] = ["conn_thread_launch", "conn_thread_send"];

#[tokio::test]
async fn task_refusal_a_refused_launch_relays_the_conn_server_model_refusal_and_sends_no_prompt() {
    let (error, calls) = first_turn(
        false,
        refused("model_refused", MODEL_TEXT),
        Reply::Result(sent()),
    )
    .await;
    assert_eq!(error, format!("tasks.model_refused: {MODEL_TEXT}"));
    assert_eq!(calls, LAUNCHED);
}

#[tokio::test]
async fn task_refusal_a_refused_launch_over_sse_relays_the_conn_server_effort_refusal() {
    let (error, calls) = first_turn(
        true,
        refused("effort_refused", EFFORT_TEXT),
        Reply::Result(sent()),
    )
    .await;
    assert_eq!(error, format!("tasks.effort_refused: {EFFORT_TEXT}"));
    assert_eq!(calls, LAUNCHED);
}

#[tokio::test]
async fn task_refusal_an_idle_launch_then_a_refused_first_send_relays_the_conn_server_effort_refusal()
 {
    let (error, calls) =
        first_turn(false, launched(), refused("effort_refused", EFFORT_TEXT)).await;
    assert_eq!(error, format!("tasks.effort_refused: {EFFORT_TEXT}"));
    assert_eq!(calls, SENT);
}

#[tokio::test]
async fn task_refusal_an_idle_launch_then_a_refused_first_send_over_sse_relays_the_model_refusal() {
    let (error, calls) = first_turn(true, launched(), refused("model_refused", MODEL_TEXT)).await;
    assert_eq!(error, format!("tasks.model_refused: {MODEL_TEXT}"));
    assert_eq!(calls, SENT);
}

#[tokio::test]
async fn task_refusal_a_refused_follow_up_send_keeps_its_prompt_private() {
    let conn_server = ConnServer::new(
        true,
        vec![launched()],
        vec![refused("model_refused", MODEL_TEXT)],
    );
    let [result] = turns(
        &conn_server,
        vec![TaskTurn {
            instance_id: 7,
            request_id: uuid::Uuid::new_v4(),
            target: TaskTurnTarget::Existing {
                thread_id: "task-thread".into(),
            },
            prompt: format!("Follow up. {PRIVATE}"),
            agent_home_files: Vec::new(),
        }],
    )
    .await
    .try_into()
    .unwrap();
    assert_eq!(
        result.unwrap_err(),
        format!("tasks.model_refused: {MODEL_TEXT}")
    );
    assert_eq!(conn_server.names(), ["conn_thread_send"]);
}

#[tokio::test]
async fn task_refusal_a_512_byte_text_is_relayed_unchanged() {
    let ascii = "a".repeat(512);
    let (error, _) = first_turn(false, refused("model_refused", &ascii), launched()).await;
    assert_eq!(error, format!("tasks.model_refused: {ascii}"));
}

#[tokio::test]
async fn task_refusal_a_512_byte_multibyte_text_is_relayed_unchanged() {
    // 170 three-byte characters and two ASCII bytes make 512 bytes.
    let multibyte = format!("{}ab", "€".repeat(170));
    assert_eq!(multibyte.len(), 512);
    let (error, _) = first_turn(true, launched(), refused("effort_refused", &multibyte)).await;
    assert_eq!(error, format!("tasks.effort_refused: {multibyte}"));
}

#[tokio::test]
async fn task_refusal_over_513_bytes_takes_the_generic_failure_without_truncation() {
    let over = [
        "a".repeat(513),
        format!("{}abc", "€".repeat(170)),
        // A character that would cross the limit is not cut: the whole text is refused.
        format!("{}€", "a".repeat(510)),
        format!("{PRIVATE} {}", "b".repeat(600)),
    ];
    for text in over {
        assert!(text.len() > 512);
        let (error, calls) = first_turn(false, refused("model_refused", &text), launched()).await;
        assert_eq!(error, GENERIC_LAUNCH, "{text}");
        assert_eq!(calls, LAUNCHED);
        let (error, _) = first_turn(true, launched(), refused("effort_refused", &text)).await;
        assert_eq!(error, GENERIC_SEND, "{text}");
    }
}

#[tokio::test]
async fn task_refusal_blank_and_control_text_take_the_generic_failure() {
    for text in [
        "",
        " ",
        "\t \u{3000}",
        "two\nlines",
        "carriage\rreturn",
        "tab\there",
        "nul\0byte",
        "escape\u{1b}[31m",
        "next\u{85}line",
        "line\u{2028}separator",
        "para\u{2029}graph",
        " Leading and trailing space is kept, so it is never trimmed. ",
    ] {
        let (error, _) = first_turn(false, refused("model_refused", text), launched()).await;
        if text.starts_with(' ') && text.trim().len() > 1 {
            // Printable text with outer spaces qualifies and stays exactly as sent.
            assert_eq!(error, format!("tasks.model_refused: {text}"));
        } else {
            assert_eq!(error, GENERIC_LAUNCH, "{text:?}");
        }
        let (error, _) = first_turn(true, launched(), refused("effort_refused", text)).await;
        if text.starts_with(' ') && text.trim().len() > 1 {
            assert_eq!(error, format!("tasks.effort_refused: {text}"));
        } else {
            assert_eq!(error, GENERIC_SEND, "{text:?}");
        }
    }
}

/// Old Conn Servers, the generic `invalid_request` code, unknown codes, malformed markers and
/// other failure shapes all take the generic failure, never the Conn Server's legacy text.
#[tokio::test]
async fn task_refusal_unmarked_unknown_and_malformed_refusals_take_the_generic_failure() {
    let text = |value: Value| json!({"content": [{"type": "text", "text": value.to_string()}], "isError": true});
    let raw = |text: &str| json!({"content": [{"type": "text", "text": text}], "isError": true});
    let marker = json!({"code": "model_refused", "message": MODEL_TEXT});
    let replies = [
        // An old Conn Server: legacy `code` and `message` only, even with the generic code.
        failure(None),
        // Unknown or inexact codes.
        failure(Some(
            json!({"code": "invalid_request", "message": MODEL_TEXT}),
        )),
        failure(Some(
            json!({"code": "Model_Refused", "message": MODEL_TEXT}),
        )),
        failure(Some(
            json!({"code": "model_refused ", "message": MODEL_TEXT}),
        )),
        failure(Some(
            json!({"code": "tasks.model_refused", "message": MODEL_TEXT}),
        )),
        failure(Some(
            json!({"code": "provider_refused", "message": MODEL_TEXT}),
        )),
        // Malformed markers.
        failure(Some(Value::Null)),
        failure(Some(json!(MODEL_TEXT))),
        failure(Some(json!([marker.clone()]))),
        failure(Some(json!({"code": "model_refused"}))),
        failure(Some(json!({"message": MODEL_TEXT}))),
        failure(Some(json!({"code": "model_refused", "message": 7}))),
        failure(Some(json!({"code": 1, "message": MODEL_TEXT}))),
        failure(Some(
            json!({"code": "model_refused", "message": MODEL_TEXT, "detail": PRIVATE}),
        )),
        // The marker outside an `OrchestratorMcpFailure` text item.
        text(
            json!({"_tag": "WorktreeMcpFailure", "code": "invalid_request", "message": PRIVATE, "task_refusal": marker}),
        ),
        text(json!({"code": "invalid_request", "message": PRIVATE, "task_refusal": marker})),
        json!({"content": [{"type": "image", "text": text(json!({})).to_string()}], "isError": true}),
        json!({"content": [], "isError": true}),
        json!({"content": "text", "isError": true}),
        json!({"isError": true, "structuredContent": {"task_refusal": marker}}),
        {
            let mut two = failure(Some(marker.clone()));
            two["content"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "text", "text": PRIVATE}));
            two
        },
        // Raw prose, even naming the code, is never matched.
        raw(&format!("invalid_request: {MODEL_TEXT} {PRIVATE}")),
        raw(&format!("model_refused {MODEL_TEXT}")),
        raw(&format!(
            "{{\"_tag\":\"OrchestratorMcpFailure\",\"task_refusal\":{marker} {PRIVATE}"
        )),
    ];
    for reply in replies {
        for sse in [false, true] {
            let (error, calls) = first_turn(sse, Reply::Result(reply.clone()), launched()).await;
            assert_eq!(error, GENERIC_LAUNCH, "{reply}");
            assert_eq!(calls, LAUNCHED);
            let (error, _) = first_turn(sse, launched(), Reply::Result(reply.clone())).await;
            assert_eq!(error, GENERIC_SEND, "{reply}");
        }
    }
}

/// An unmarked refusal as the Conn Server serializes it, with a synthetic secret in its message.
fn unmarked(code: Value) -> Reply {
    let failure = json!({
        "_tag": "OrchestratorMcpFailure",
        "code": code,
        "message": format!("The folder is taken. TOKEN={PRIVATE}"),
    });
    Reply::Result(
        json!({"content": [{"type": "text", "text": failure.to_string()}], "isError": true}),
    )
}

/// An unmarked refusal names its tool and its machine code, and never its message.
#[tokio::test]
async fn refusal_code_of_an_unmarked_refusal_is_named_without_its_message() {
    let longest = "x".repeat(64);
    for code in [
        "folder_owned_by_other_project",
        "orchestration_error",
        &longest,
    ] {
        for sse in [false, true] {
            // `turns` checks that no error holds PRIVATE.
            let (error, calls) = first_turn(sse, unmarked(json!(code)), launched()).await;
            assert_eq!(error, format!("{GENERIC_LAUNCH} ({code})"));
            assert_eq!(calls, LAUNCHED);
            let (error, calls) = first_turn(sse, launched(), unmarked(json!(code))).await;
            assert_eq!(error, format!("{GENERIC_SEND} ({code})"));
            assert_eq!(calls, SENT);
        }
    }
}

/// A code that is not one short plain ASCII word is dropped whole: never cut, trimmed or escaped.
/// So is the catch-all `invalid_request`, and the code of a failure whose `task_refusal` is bad.
#[tokio::test]
async fn refusal_code_that_is_unsafe_or_generic_stays_on_the_tool_only_refusal() {
    for code in [
        json!("x".repeat(65)),
        // Reads as a hexadecimal credential.
        json!("a".repeat(64)),
        json!(""),
        json!(" folder_owned"),
        json!("folder_owned\n"),
        json!("folder\nowned"),
        json!("folder\u{0}owned"),
        json!("folder\u{1b}[31m"),
        json!("folder\u{2028}owned"),
        json!("földer_owned"),
        json!("folder owned by another project"),
        json!("folder_owned) (more"),
        json!(format!("TOKEN={PRIVATE}")),
        json!("ghp_synthetic_test_value"),
        json!("invalid_request"),
        json!(7),
        json!(["folder_owned"]),
        Value::Null,
    ] {
        let (error, _) = first_turn(false, unmarked(code.clone()), launched()).await;
        assert_eq!(error, GENERIC_LAUNCH, "{code}");
        let (error, _) = first_turn(true, launched(), unmarked(code.clone())).await;
        assert_eq!(error, GENERIC_SEND, "{code}");
    }
    for marker in [
        json!({"code": "provider_refused", "message": MODEL_TEXT}),
        json!({"code": "model_refused", "message": "two\nlines"}),
        json!({"code": "model_refused"}),
    ] {
        let failure = json!({
            "_tag": "OrchestratorMcpFailure",
            "code": "folder_owned_by_other_project",
            "message": PRIVATE,
            "task_refusal": marker,
        });
        let reply =
            json!({"content": [{"type": "text", "text": failure.to_string()}], "isError": true});
        let (error, _) = first_turn(false, Reply::Result(reply), launched()).await;
        assert_eq!(error, GENERIC_LAUNCH, "{marker}");
    }
}

#[tokio::test]
async fn task_refusal_transport_and_protocol_failures_keep_their_codes() {
    let marker = json!({"code": "model_refused", "message": MODEL_TEXT});
    let (error, _) = first_turn(false, Reply::Status(StatusCode::BAD_GATEWAY), launched()).await;
    assert_eq!(
        error,
        "conn.request_failed: Conn returned HTTP 502 Bad Gateway"
    );
    let (error, _) = first_turn(true, launched(), Reply::Status(StatusCode::FORBIDDEN)).await;
    assert_eq!(
        error,
        "conn.request_failed: Conn returned HTTP 403 Forbidden"
    );
    // A JSON-RPC error, even one carrying a marker, is no tool refusal.
    let rpc = json!({"jsonrpc": "2.0", "id": 1, "error": {
        "code": -32602, "message": PRIVATE, "data": {"task_refusal": marker}
    }});
    let (error, _) = first_turn(false, Reply::Rpc(rpc.clone()), launched()).await;
    assert_eq!(error, GENERIC_LAUNCH);
    let (error, _) = first_turn(true, launched(), Reply::Rpc(rpc)).await;
    assert_eq!(
        error,
        "conn.response_invalid: Conn returned an unreadable MCP answer"
    );
    // An answer over the reply limit is unreadable, marked or not.
    let (error, _) = first_turn(false, Reply::Oversized(600 * 1024), launched()).await;
    assert_eq!(
        error,
        "conn.response_invalid: Conn returned an unreadable MCP answer"
    );
}

/// A first prompt whose acknowledgement was lost is retried with the same request IDs, and the
/// Conn Server answers with its accepted run without delivering the prompt again. A retried
/// refused launch gets the same refusal and sends no prompt.
#[tokio::test]
async fn task_refusal_retries_are_idempotent_after_a_lost_acknowledgement() {
    let request = uuid::Uuid::new_v4();
    let conn_server = ConnServer::new(
        false,
        vec![launched()],
        vec![
            Reply::Status(StatusCode::BAD_GATEWAY),
            Reply::Result(sent()),
        ],
    );
    let results = turns(&conn_server, vec![new_turn(request), new_turn(request)]).await;
    assert_eq!(
        results[0].as_ref().unwrap_err(),
        "conn.request_failed: Conn returned HTTP 502 Bad Gateway"
    );
    let accepted = results[1].as_ref().unwrap();
    assert_eq!(
        (accepted.thread_id.as_str(), accepted.run_id.as_str()),
        ("task-thread", "run:task-thread:1")
    );
    assert_eq!(
        *conn_server.delivered.lock().unwrap(),
        [request.to_string()]
    );
    let calls = conn_server.calls.lock().unwrap().clone();
    for (name, arguments) in calls
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "conn_thread_launch" | "conn_thread_send"))
    {
        assert_eq!(arguments["clientRequestId"], request.to_string(), "{name}");
    }

    let conn_server = ConnServer::new(
        true,
        vec![refused("effort_refused", EFFORT_TEXT)],
        vec![Reply::Result(sent())],
    );
    let results = turns(&conn_server, vec![new_turn(request), new_turn(request)]).await;
    for result in results {
        assert_eq!(
            result.unwrap_err(),
            format!("tasks.effort_refused: {EFFORT_TEXT}")
        );
    }
    assert!(
        !conn_server
            .names()
            .iter()
            .any(|name| name == "conn_thread_send")
    );
}

/// 2E-20: an idle launch on X whose first send is refused, corrected to Y and back to X with the same request. Each
/// retry replays the launch, which answers with the thread's selection as it is now; the relay configures the
/// corrected selection on that thread before it sends the prompt, and the prompt is delivered once.
#[tokio::test]
async fn task_refusal_a_corrected_retry_configures_the_replayed_idle_launch_before_the_send() {
    let request = uuid::Uuid::new_v4();
    let x = model("claudeAgent", "claude-opus-5-5", Some("medium"));
    let y = model("claudeAgent", "claude-sonnet-5-5", Some("low"));
    let on = |model: &TaskTurnModel| {
        turn_to(
            request,
            TaskTurnTarget::New {
                title: "Task".into(),
                model: model.clone(),
            },
        )
    };
    let conn_server = ConnServer::new(
        false,
        vec![launched()],
        vec![
            refused("model_refused", MODEL_TEXT),
            refused("model_refused", MODEL_TEXT),
            Reply::Result(sent()),
        ],
    );
    let results = turns(&conn_server, vec![on(&x), on(&y), on(&x)]).await;
    for refused in &results[..2] {
        assert_eq!(
            refused.as_ref().unwrap_err(),
            &format!("tasks.model_refused: {MODEL_TEXT}")
        );
    }
    let accepted = results[2].as_ref().unwrap();
    assert_eq!(
        (accepted.thread_id.as_str(), accepted.run_id.as_str()),
        ("task-thread", "run:task-thread:1")
    );
    assert_eq!(
        conn_server.names(),
        [
            "conn_thread_launch",
            "conn_thread_send",
            // Y: the replayed launch is still on X.
            "conn_thread_launch",
            "conn_thread_configure",
            "conn_thread_configure",
            "conn_thread_send",
            // Back to X: the thread now holds Y, so X is configured again.
            "conn_thread_launch",
            "conn_thread_configure",
            "conn_thread_configure",
            "conn_thread_send",
        ]
    );
    let calls = conn_server.calls.lock().unwrap().clone();
    let configured: Vec<Value> = calls
        .iter()
        .filter(|(name, arguments)| {
            name == "conn_thread_configure" && arguments.get("modelSelection").is_some()
        })
        .map(|(_, arguments)| arguments.clone())
        .collect();
    assert_eq!(
        configured,
        [
            json!({"threadId": "task-thread", "modelSelection": {
                "instanceId": "claudeAgent", "model": "claude-sonnet-5-5", "effort": "low", "exact": true
            }}),
            json!({"threadId": "task-thread", "modelSelection": {
                "instanceId": "claudeAgent", "model": "claude-opus-5-5", "effort": "medium", "exact": true
            }}),
        ]
    );
    assert_eq!(
        *conn_server.saved.lock().unwrap(),
        json!({"instanceId": "claudeAgent", "model": "claude-opus-5-5",
               "options": [{"id": "driverEffort", "value": "medium"}]})
    );
    for (name, arguments) in calls
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "conn_thread_launch" | "conn_thread_send"))
    {
        assert_eq!(arguments["clientRequestId"], request.to_string(), "{name}");
    }
    assert_eq!(
        *conn_server.delivered.lock().unwrap(),
        [request.to_string()]
    );

    // An unchanged retry of the refused launch needs no configure.
    let conn_server = ConnServer::new(
        true,
        vec![launched()],
        vec![refused("model_refused", MODEL_TEXT), Reply::Result(sent())],
    );
    let results = turns(&conn_server, vec![on(&x), on(&x)]).await;
    assert!(results[0].is_err());
    results[1].as_ref().unwrap();
    assert!(
        !conn_server
            .names()
            .iter()
            .any(|name| name == "conn_thread_configure")
    );
}

#[tokio::test]
async fn task_refusal_an_accepted_first_turn_is_dispatched() {
    for sse in [false, true] {
        let conn_server = ConnServer::new(sse, vec![launched()], vec![Reply::Result(sent())]);
        let [result] = turns(&conn_server, vec![new_turn(uuid::Uuid::new_v4())])
            .await
            .try_into()
            .unwrap();
        let accepted = result.unwrap();
        assert_eq!(accepted.run_id, "run:task-thread:1");
        assert_eq!(conn_server.names(), SENT);
    }
}

/// Runs one turn against a Conn Server that accepts the launch and the prompt. Returns the result
/// and the tool calls the Conn Server saw.
async fn one_turn_on(
    conn_server: std::sync::Arc<ConnServer>,
    turn: TaskTurn,
) -> (
    Result<orbit_proto::rpc::TaskTurnReply, String>,
    Vec<(String, Value)>,
) {
    let [result] = turns(&conn_server, vec![turn]).await.try_into().unwrap();
    let calls = conn_server.calls.lock().unwrap().clone();
    (result, calls)
}

async fn one_turn(
    turn: TaskTurn,
) -> (
    Result<orbit_proto::rpc::TaskTurnReply, String>,
    Vec<(String, Value)>,
) {
    one_turn_on(
        ConnServer::new(false, vec![launched()], vec![Reply::Result(sent())]),
        turn,
    )
    .await
}

/// The arguments of the first call named `name`.
fn arguments(calls: &[(String, Value)], name: &str) -> Value {
    calls
        .iter()
        .find(|(call, _)| call == name)
        .unwrap_or_else(|| panic!("no {name} call in {calls:?}"))
        .1
        .clone()
}

#[tokio::test]
async fn model_selection_sends_the_effort_neutral_for_any_instance_and_model() {
    for (instance, name, effort) in [
        // A custom instance ID: the Conn Server maps the effort by its driver, not the Orbit Agent.
        ("codex-work", "gpt-5.5", "high"),
        ("claudeAgent", "claude-opus-5-5", "low"),
        // Tiered IDs and efforts go verbatim.
        ("claudeAgent", "claude-opus-5-5[1m]", "xhigh"),
    ] {
        let (result, calls) = one_turn(new_turn_on(model(instance, name, Some(effort)))).await;
        result.unwrap();
        assert_eq!(
            arguments(&calls, "conn_thread_launch")["modelSelection"],
            json!({"instanceId": instance, "model": name, "effort": effort, "exact": true})
        );
    }
}

/// Without an effort the selection still carries `exact`, so the Conn Server checks the model.
#[tokio::test]
async fn model_selection_an_omitted_effort_sends_no_effort_but_asks_for_the_model_check() {
    let (result, calls) = one_turn(new_turn_on(model("codex-work", "gpt-5.5", None))).await;
    result.unwrap();
    assert_eq!(
        arguments(&calls, "conn_thread_launch")["modelSelection"],
        json!({"instanceId": "codex-work", "model": "gpt-5.5", "exact": true})
    );
}

/// An older Conn Server takes the unknown `effort` and `exact` keys and runs any model on its
/// default effort. The Orbit Agent sees the saved selection still holds them and refuses the turn:
/// the effort as an effort refusal, a selection without effort as a model refusal.
#[tokio::test]
async fn model_selection_an_older_conn_server_that_ignores_the_selection_is_refused() {
    let conn_server = ConnServer::new(false, vec![launched()], vec![Reply::Result(sent())]);
    conn_server
        .old
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (result, calls) = one_turn_on(
        conn_server,
        new_turn_on(model("codex-work", "gpt-5.5", Some("high"))),
    )
    .await;
    assert_eq!(
        result.unwrap_err(),
        "tasks.effort_refused: The Conn Server did not apply the task's reasoning effort. Update the Conn Server."
    );
    assert!(calls.iter().all(|(name, _)| name != "conn_thread_send"));

    // Without an effort the model is still unchecked: refused as a model refusal.
    let conn_server = ConnServer::new(false, vec![launched()], vec![Reply::Result(sent())]);
    conn_server
        .old
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (result, calls) = one_turn_on(
        conn_server,
        new_turn_on(model("codex-work", "gpt-5.5", None)),
    )
    .await;
    assert_eq!(
        result.unwrap_err(),
        "tasks.model_refused: The Conn Server did not check the task's model. Update the Conn Server."
    );
    assert!(calls.iter().all(|(name, _)| name != "conn_thread_send"));
}

/// The same for `Configure`: an older Conn Server leaves `exact` in the saved selection.
#[tokio::test]
async fn model_selection_an_older_conn_server_that_ignores_a_configure_is_refused() {
    for effort in [None, Some("low")] {
        let conn_server = ConnServer::new(false, vec![launched()], vec![Reply::Result(sent())]);
        conn_server
            .old
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (result, calls) = one_turn_on(
            conn_server,
            turn_to(
                uuid::Uuid::new_v4(),
                TaskTurnTarget::Configure {
                    thread_id: "task-thread".into(),
                    model: model("codex-work", "gpt-5.5", effort),
                },
            ),
        )
        .await;
        let expected = if effort.is_some() {
            "tasks.effort_refused: The Conn Server did not apply the task's reasoning effort. Update the Conn Server."
        } else {
            "tasks.model_refused: The Conn Server did not check the task's model. Update the Conn Server."
        };
        assert_eq!(result.unwrap_err(), expected);
        assert!(calls.iter().all(|(name, _)| name != "conn_thread_send"));
    }
}

#[tokio::test]
async fn model_selection_configure_selects_the_model_then_sends_the_prompt() {
    let request = uuid::Uuid::new_v4();
    let (result, calls) = one_turn(turn_to(
        request,
        TaskTurnTarget::Configure {
            thread_id: "task-thread".into(),
            model: model("codex-work", "gpt-5.5", Some("low")),
        },
    ))
    .await;
    let accepted = result.unwrap();
    assert_eq!(
        (accepted.thread_id.as_str(), accepted.run_id.as_str()),
        ("task-thread", "run:task-thread:1")
    );
    let names: Vec<&str> = calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "conn_thread_configure",
            // The read back that shows the effort was applied.
            "conn_thread_configure",
            "conn_thread_send"
        ]
    );
    assert_eq!(
        calls[0].1,
        json!({
            "threadId": "task-thread",
            "modelSelection": {
                "instanceId": "codex-work", "model": "gpt-5.5", "effort": "low", "exact": true
            }
        })
    );
    assert_eq!(calls[1].1, json!({"threadId": "task-thread"}));
    assert_eq!(calls[2].1["threadId"], "task-thread");
    assert_eq!(calls[2].1["clientRequestId"], request.to_string());
    assert_eq!(calls[2].1["mode"], "queue");
}

#[tokio::test]
async fn model_selection_configure_without_effort_sends_none_and_reads_back_the_check() {
    let (result, calls) = one_turn(turn_to(
        uuid::Uuid::new_v4(),
        TaskTurnTarget::Configure {
            thread_id: "task-thread".into(),
            model: model("claudeAgent", "claude-opus-5-5", None),
        },
    ))
    .await;
    result.unwrap();
    let names: Vec<&str> = calls.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "conn_thread_configure",
            // The read back that shows the Conn Server checked the selection.
            "conn_thread_configure",
            "conn_thread_send"
        ]
    );
    assert_eq!(
        calls[0].1["modelSelection"],
        json!({"instanceId": "claudeAgent", "model": "claude-opus-5-5", "exact": true})
    );
}

#[tokio::test]
async fn model_selection_a_refused_configure_relays_the_conn_server_refusal_and_sends_nothing() {
    // A Conn Server that refuses `conn_thread_configure` with a marked effort refusal.
    let conn_server = ConnServer::new(false, vec![launched()], vec![Reply::Result(sent())]);
    conn_server
        .configure
        .lock()
        .unwrap()
        .replace(refused("effort_refused", EFFORT_TEXT));
    let (result, _) = one_turn_on(
        conn_server.clone(),
        turn_to(
            uuid::Uuid::new_v4(),
            TaskTurnTarget::Configure {
                thread_id: "task-thread".into(),
                model: model("codex-work", "gpt-5.5", Some("low")),
            },
        ),
    )
    .await;
    assert_eq!(
        result.unwrap_err(),
        format!("tasks.effort_refused: {EFFORT_TEXT}")
    );
    assert_eq!(conn_server.names(), ["conn_thread_configure"]);
}

fn observed(thread: &str, event: Event) -> Observation {
    let event_id = match &event {
        Event::Input { request_id, .. } | Event::Approval { request_id, .. } => {
            format!("{thread}:waiting_for_input:{request_id}")
        }
        Event::Cleared { request_id } => format!("{thread}:input_resolved:{request_id}"),
        other => panic!("not a request event: {other:?}"),
    };
    Observation {
        instance_id: 7,
        event_id,
        thread_id: thread.into(),
        project_id: "p".into(),
        delegated: false,
        occurred_at: chrono::Utc::now(),
        initial: false,
        event,
    }
}

fn question(thread: &str, id: &str) -> Observation {
    observed(
        thread,
        Event::Input {
            run_id: Some(format!("run:{thread}:1")),
            request_id: id.into(),
        },
    )
}

fn approval(thread: &str, id: &str) -> Observation {
    observed(
        thread,
        Event::Approval {
            run_id: Some(format!("run:{thread}:1")),
            request_id: id.into(),
        },
    )
}

fn ids(observations: &[Observation]) -> Vec<&str> {
    observations.iter().map(|o| o.event_id.as_str()).collect()
}

/// A question and a higher-priority approval wait on one thread at once. The question is
/// answered while the relay is disconnected: the reconnect snapshot reports only the
/// approval, so the question resolves once and the approval stays open.
#[test]
fn a_hidden_question_answered_while_disconnected_resolves_once() {
    let mut open = OpenRequests::default();
    open.observe(question("t1", "q1"));
    open.observe(approval("t1", "a1"));
    assert_eq!(open.waiting("t1"), ["q1", "a1"]);

    let snapshot = [approval("t1", "a1")];
    let cleared = open.cleared(&snapshot, chrono::Utc::now());
    assert_eq!(ids(&cleared), ["t1:input_resolved:q1"]);
    assert_eq!(
        cleared[0].event,
        Event::Cleared {
            request_id: "q1".into()
        }
    );
    for observation in cleared {
        open.observe(observation);
    }
    assert_eq!(open.waiting("t1"), ["a1"]);

    // A second reconnect with the same snapshot resolves nothing again.
    assert!(open.cleared(&snapshot, chrono::Utc::now()).is_empty());
    assert_eq!(open.waiting("t1"), ["a1"]);
}

/// Each open request on a thread resolves on its own, a replayed wait is not counted twice,
/// and other threads keep their waits.
#[test]
fn each_open_request_per_thread_resolves_on_its_own() {
    let mut open = OpenRequests::default();
    open.observe(question("t1", "q1"));
    open.observe(approval("t1", "a1"));
    open.observe(approval("t1", "a1"));
    open.observe(question("t2", "q2"));
    assert_eq!(open.waiting("t1"), ["q1", "a1"]);

    open.observe(observed(
        "t1",
        Event::Cleared {
            request_id: "a1".into(),
        },
    ));
    assert_eq!(open.waiting("t1"), ["q1"]);
    assert_eq!(open.waiting("t2"), ["q2"]);

    // Both threads were answered while disconnected: each request resolves once.
    let cleared = open.cleared(&[], chrono::Utc::now());
    assert_eq!(
        ids(&cleared),
        ["t1:input_resolved:q1", "t2:input_resolved:q2"]
    );
    for observation in cleared {
        open.observe(observation);
    }
    assert!(open.waiting("t1").is_empty());
    assert!(open.cleared(&[], chrono::Utc::now()).is_empty());
}

mod task_history {
    //! `task.history` against a Conn Server stand-in that pages as Conn's
    //! `conn-engine/src/task_history.rs` does.

    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        extract::{Path, Query, State},
        http::{HeaderMap, StatusCode},
        response::{IntoResponse as _, Response},
        routing::get,
    };
    use orbit_agent::conn_relay::{Access, HISTORY_OVERSIZED, Instances, Relay, Session};
    use orbit_proto::conn::ReceiptFile;
    use orbit_proto::rpc::{
        Answer, TASK_HISTORY_MAX_REPLY_BYTES, TaskHistory, TaskHistoryReply, TaskHistoryStatus,
    };
    use serde_json::{Value, json};
    use zeroize::Zeroizing;

    /// Conn's `MAX_PAGE_BYTES`.
    const CONN_SERVER_PAGE_BYTES: usize = 1024 * 1024;

    struct Observer(String);

    impl Instances for Observer {
        async fn sync_home_files(
            &self,
            _: u64,
            _: Vec<orbit_proto::instance::AgentHomeFile>,
            _: std::time::Instant,
        ) -> Result<(), String> {
            unreachable!("no turn is sent")
        }

        async fn session(&self, instance: u64, access: Access) -> Result<Session, String> {
            assert_eq!(instance, 7);
            assert!(matches!(access, Access::Observe), "the observer session");
            Ok(Session::new(
                self.0.clone(),
                Zeroizing::new("observe-1".into()),
            ))
        }

        async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
            unreachable!("reading history reads no receipt")
        }
    }

    /// One request the stand-in answered: route, cursor and limit.
    type Seen = (String, Option<String>, usize);

    type Answerer = dyn Fn(&str, Option<&str>, usize) -> (StatusCode, Value) + Send + Sync;

    #[derive(Clone)]
    struct Fake {
        answer: Arc<Answerer>,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    async fn route(
        State(fake): State<Fake>,
        Path((thread, route)): Path<(String, String)>,
        Query(query): Query<std::collections::HashMap<String, String>>,
        headers: HeaderMap,
    ) -> Response {
        assert_eq!(headers["authorization"], "Bearer observe-1");
        assert_eq!(thread, "t1");
        let limit = query["limit"].parse().unwrap();
        let cursor = query.get("cursor").map(String::as_str);
        fake.seen
            .lock()
            .unwrap()
            .push((route.clone(), cursor.map(str::to_owned), limit));
        let (status, body) = (fake.answer)(&route, cursor, limit);
        (status, Json(body)).into_response()
    }

    /// A relay whose task Instance's Conn answers with `answer`, and the requests it saw.
    async fn relay(
        answer: impl Fn(&str, Option<&str>, usize) -> (StatusCode, Value) + Send + Sync + 'static,
    ) -> (Relay<Observer>, Arc<Mutex<Vec<Seen>>>) {
        let fake = Fake {
            answer: Arc::new(answer),
            seen: Arc::default(),
        };
        let seen = fake.seen.clone();
        let router = Router::new()
            .route("/api/orbit/threads/{thread}/{route}", get(route))
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (
            Relay::new(Observer(origin), "/srv/workspace").unwrap(),
            seen,
        )
    }

    fn entry(n: usize, text: &str) -> Value {
        json!({"itemId": format!("turn-item:{n}"), "runId": "run:t1:1",
               "type": "assistant_message", "role": "assistant", "status": "completed",
               "text": text, "phase": "final_answer", "attachmentCount": 0, "streaming": false})
    }

    fn child(n: usize) -> Value {
        json!({"threadId": format!("child-{n:03}"), "projectId": "p1",
               "createdAt": "2026-12-18T10:00:00.000Z", "archived": false,
               "delegatedFrom": {"environmentId": "env-1", "threadId": "t1"}})
    }

    /// Conn's paging: `limit` entries after the cursor, at most 1 MiB of encoded entries with
    /// the first always taken; one omitted tool item follows each entry. Cursors are `e<n>` and
    /// `c<n>`, the index of the next row.
    fn conn_server(
        entries: Vec<Value>,
        children: Vec<Value>,
    ) -> impl Fn(&str, Option<&str>, usize) -> (StatusCode, Value) + Send + Sync + 'static {
        move |route, cursor, limit| {
            let tag = if route == "export" { "e" } else { "c" };
            let start = cursor.map_or(0, |c| c.strip_prefix(tag).unwrap().parse().unwrap());
            if route == "children" {
                let end = (start + limit).min(children.len());
                let more = end < children.len();
                return (
                    StatusCode::OK,
                    json!({"version": 1, "threadId": "t1", "environmentId": "env-1",
                           "children": children[start..end], "nextCursor": more.then(|| format!("c{end}")),
                           "hasMore": more}),
                );
            }
            let mut page = Vec::new();
            let mut bytes = 0;
            for entry in &entries[start..] {
                let cost = serde_json::to_vec(entry).unwrap().len() + 1;
                if page.len() == limit
                    || (!page.is_empty() && bytes + cost > CONN_SERVER_PAGE_BYTES)
                {
                    break;
                }
                bytes += cost;
                page.push(entry.clone());
            }
            let end = start + page.len();
            let more = end < entries.len();
            (
                StatusCode::OK,
                json!({"version": 1, "threadId": "t1", "delegatedFrom": null, "items": page,
                       "omittedItems": page.len(), "nextCursor": more.then(|| format!("e{end}")),
                       "hasMore": more}),
            )
        }
    }

    fn call(limit: Option<u32>) -> TaskHistory {
        TaskHistory {
            instance_id: 7,
            thread_id: "t1".into(),
            include_export: true,
            export_cursor: None,
            include_children: true,
            children_cursor: None,
            limit,
        }
    }

    fn ids(reply: &TaskHistoryReply) -> Vec<String> {
        reply
            .items
            .iter()
            .map(|item| item.item_id.clone())
            .collect()
    }

    fn answer_len(reply: &TaskHistoryReply) -> usize {
        serde_json::to_vec(&Answer::Ok(reply)).unwrap().len()
    }

    /// The caller pages the export and the children independently, each with its own cursor,
    /// until neither has more.
    #[tokio::test]
    async fn a_caller_pages_the_export_and_the_children_with_their_cursors() {
        let entries: Vec<_> = (0..7).map(|n| entry(n, "text")).collect();
        let (relay, seen) = relay(conn_server(entries, (0..4).map(child).collect())).await;
        let mut next = call(Some(3));
        let (mut items, mut children) = (Vec::new(), Vec::new());
        loop {
            let reply = relay.task_history(next.clone()).await.unwrap();
            assert_eq!(reply.status, TaskHistoryStatus::Complete);
            assert_eq!(reply.thread_id, "t1");
            items.extend(ids(&reply));
            children.extend(reply.children.iter().map(|c| c.thread_id.clone()));
            next.include_export = reply.export_has_more;
            next.export_cursor = reply.export_next_cursor;
            next.include_children = reply.children_has_more;
            next.children_cursor = reply.children_next_cursor;
            if !next.include_export && !next.include_children {
                break;
            }
        }
        let expected: Vec<_> = (0..7).map(|n| format!("turn-item:{n}")).collect();
        assert_eq!(items, expected);
        assert_eq!(
            children,
            ["child-000", "child-001", "child-002", "child-003"]
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [
                ("children".into(), None, 3),
                ("export".into(), None, 3),
                ("children".into(), Some("c3".into()), 3),
                ("export".into(), Some("e3".into()), 3),
                ("export".into(), Some("e6".into()), 3),
            ]
        );
    }

    /// A page past the NATS reply budget, counted after JSON escaping, is asked for again with
    /// the number of entries that fit.
    #[tokio::test]
    async fn a_page_past_the_reply_budget_is_asked_again_with_fewer_entries() {
        // Each control character is six bytes once JSON-escaped: about 120 KiB per entry.
        let text = "\u{1}".repeat(20 * 1024);
        let entries: Vec<_> = (0..8).map(|n| entry(n, &text)).collect();
        let (relay, seen) = relay(conn_server(entries, Vec::new())).await;
        let reply = relay.task_history(call(None)).await.unwrap();
        assert_eq!(reply.status, TaskHistoryStatus::Complete);
        assert_eq!(reply.items.len(), 4);
        assert_eq!(reply.export_next_cursor.as_deref(), Some("e4"));
        assert!(reply.export_has_more);
        assert!(answer_len(&reply) <= TASK_HISTORY_MAX_REPLY_BYTES);
        let limits: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(route, ..)| route == "export")
            .map(|(_, _, limit)| *limit)
            .collect();
        assert_eq!(limits, [50, 4]);
    }

    /// An entry that exceeds the budget by itself is left out and named, and the cursor moves
    /// past it, so the next call reads on.
    #[tokio::test]
    async fn an_entry_larger_than_the_budget_is_named_and_skipped() {
        let entries = vec![
            entry(0, &"x".repeat(TASK_HISTORY_MAX_REPLY_BYTES)),
            entry(1, "after"),
            entry(2, "later"),
        ];
        let (relay, seen) = relay(conn_server(entries, Vec::new())).await;
        let mut first = call(None);
        first.include_children = false;
        let reply = relay.task_history(first.clone()).await.unwrap();
        assert_eq!(reply.status, TaskHistoryStatus::Incomplete);
        assert_eq!(reply.reason.as_deref(), Some(HISTORY_OVERSIZED));
        assert!(reply.items.is_empty());
        assert_eq!(reply.oversized_items, ["turn-item:0"]);
        assert_eq!(reply.export_next_cursor.as_deref(), Some("e1"));
        assert_eq!(
            seen.lock().unwrap().iter().map(|s| s.2).collect::<Vec<_>>(),
            [50, 1]
        );

        let reply = relay
            .task_history(TaskHistory {
                export_cursor: reply.export_next_cursor,
                ..first
            })
            .await
            .unwrap();
        assert_eq!(reply.status, TaskHistoryStatus::Complete);
        assert_eq!(ids(&reply), ["turn-item:1", "turn-item:2"]);
        assert!(!reply.export_has_more);
    }

    /// An entry that fits the budget alone, but not beside the children, is not dropped: the
    /// call returns the children and leaves the export cursor where it was, and the next call,
    /// without children, takes the entry.
    #[tokio::test]
    async fn an_entry_that_fits_only_without_children_waits_for_the_next_call() {
        let entries = vec![
            entry(0, &"x".repeat(TASK_HISTORY_MAX_REPLY_BYTES - 4 * 1024)),
            entry(1, "after"),
        ];
        let (relay, _) = relay(conn_server(entries, (0..50).map(child).collect())).await;
        let reply = relay.task_history(call(None)).await.unwrap();
        assert_eq!(reply.status, TaskHistoryStatus::Complete);
        assert!(reply.oversized_items.is_empty());
        assert!(reply.items.is_empty());
        assert_eq!(reply.omitted_items, 0);
        assert_eq!(reply.children.len(), 50);
        assert!(reply.export_has_more);
        assert_eq!(reply.export_next_cursor, None);
        assert!(answer_len(&reply) <= TASK_HISTORY_MAX_REPLY_BYTES);

        let reply = relay
            .task_history(TaskHistory {
                include_children: false,
                export_cursor: reply.export_next_cursor,
                ..call(None)
            })
            .await
            .unwrap();
        assert_eq!(reply.status, TaskHistoryStatus::Complete);
        assert_eq!(ids(&reply), ["turn-item:0", "turn-item:1"]);
        assert!(!reply.export_has_more);
        assert!(answer_len(&reply) <= TASK_HISTORY_MAX_REPLY_BYTES);
    }

    fn export_page(
        change: impl Fn(&mut Value) + Send + Sync + 'static,
    ) -> impl Fn(&str, Option<&str>, usize) -> (StatusCode, Value) + Send + Sync + 'static {
        let page = conn_server(vec![entry(0, "a"), entry(1, "b")], vec![child(0)]);
        move |route, cursor, limit| {
            let (status, mut body) = page(route, cursor, limit);
            if route == "export" {
                change(&mut body);
            }
            (status, body)
        }
    }

    async fn refused(
        call: TaskHistory,
        change: impl Fn(&mut Value) + Send + Sync + 'static,
    ) -> String {
        let (relay, _) = relay(export_page(change)).await;
        relay.task_history(call).await.unwrap_err()
    }

    #[tokio::test]
    async fn a_page_of_another_version_is_refused() {
        let error = refused(call(None), |body| body["version"] = json!(2)).await;
        assert_eq!(
            error,
            "conn.history_version: Conn sent task history version 2; this node reads version 1"
        );
        // A page of a newer version is refused for its version, not for its new fields.
        let error = refused(call(None), |body| {
            body["version"] = json!(2);
            body["items"][0]["newField"] = json!("x");
        })
        .await;
        assert!(error.starts_with("conn.history_version:"), "{error}");
    }

    #[tokio::test]
    async fn a_stalled_or_inconsistent_cursor_is_refused() {
        let mut again = call(Some(1));
        again.export_cursor = Some("e1".into());
        let error = refused(again, |body| {
            body["nextCursor"] = json!("e1");
            body["hasMore"] = json!(true);
        })
        .await;
        assert!(error.starts_with("conn.cursor_stalled:"), "{error}");

        let error = refused(call(Some(1)), |body| body["nextCursor"] = Value::Null).await;
        assert!(
            error.contains("hasMore does not match nextCursor"),
            "{error}"
        );
        let error = refused(call(None), |body| body["nextCursor"] = json!("e9")).await;
        assert!(
            error.contains("hasMore does not match nextCursor"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_page_that_breaks_the_contract_is_refused() {
        type Change = fn(&mut Value);
        let cases: [(&str, Change); 5] = [
            ("another thread", |b| b["threadId"] = json!("t2")),
            ("more entries than the limit", |b| {
                let extra = b["items"][0].clone();
                b["items"].as_array_mut().unwrap().push(extra);
            }),
            ("twice", |b| {
                b["items"][1]["itemId"] = b["items"][0]["itemId"].clone()
            }),
            ("type's fields", |b| {
                b["items"][0]["createdBy"] = json!("user")
            }),
            ("allowlist", |b| b["items"][0]["output"] = json!("SECRET")),
        ];
        for (expected, change) in cases {
            let error = refused(call(Some(2)), change).await;
            assert!(error.starts_with("conn.response_invalid:"), "{error}");
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(!error.contains("SECRET"), "{error}");
        }
    }

    #[tokio::test]
    async fn children_out_of_order_or_of_another_parent_are_refused() {
        let cases: [(&str, Vec<Value>); 2] = [
            ("thread ID order", vec![child(1), child(0)]),
            ("not delegated by this thread", {
                let mut other = child(0);
                other["delegatedFrom"]["threadId"] = json!("t9");
                vec![other]
            }),
        ];
        for (expected, children) in cases {
            let (relay, _) = relay(conn_server(Vec::new(), children)).await;
            let error = relay.task_history(call(None)).await.unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    /// Conn's refusals reach the caller as coded errors. The body is never passed on.
    #[tokio::test]
    async fn conns_refusals_become_coded_errors_without_the_body() {
        let cases = [
            (
                StatusCode::BAD_REQUEST,
                "invalid_limit",
                "conn.invalid_limit:",
            ),
            (
                StatusCode::BAD_REQUEST,
                "invalid_cursor",
                "conn.invalid_cursor:",
            ),
            (
                StatusCode::FORBIDDEN,
                "observer_required",
                "conn.observer_required:",
            ),
            (
                StatusCode::NOT_FOUND,
                "thread_not_found",
                "conn.thread_not_found:",
            ),
            (StatusCode::NOT_FOUND, "", "conn.history_unsupported:"),
            (
                StatusCode::UNAUTHORIZED,
                "invalid_credential",
                "conn.unauthorized:",
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "orbit_export_failed",
                "conn.request_failed:",
            ),
        ];
        for (status, reason, code) in cases {
            let (relay, _) = relay(move |_, _, _| {
                (
                    status,
                    json!({"_tag": "X", "reason": reason, "message": "SECRET-BODY"}),
                )
            })
            .await;
            let error = relay.task_history(call(None)).await.unwrap_err();
            assert!(error.starts_with(code), "{status} {reason}: {error}");
            assert!(!error.contains("SECRET"), "{error}");
        }
    }

    /// A malformed call is refused before Conn is asked.
    #[tokio::test]
    async fn a_malformed_call_is_refused_before_conn_is_asked() {
        let (relay, seen) = relay(conn_server(Vec::new(), Vec::new())).await;
        let mut bad_thread = call(None);
        bad_thread.thread_id = "../t1".into();
        let mut nothing = call(None);
        nothing.include_export = false;
        nothing.include_children = false;
        let mut stray = call(None);
        stray.include_children = false;
        stray.children_cursor = Some("c1".into());
        let mut bad_cursor = call(None);
        bad_cursor.export_cursor = Some("e 1".into());
        for (bad, code) in [
            (bad_thread, "conn.invalid_thread:"),
            (nothing, "validation.failed:"),
            (stray, "validation.failed:"),
            (bad_cursor, "conn.invalid_cursor:"),
        ] {
            let error = relay.task_history(bad).await.unwrap_err();
            assert!(error.starts_with(code), "{error}");
        }
        assert!(seen.lock().unwrap().is_empty());
    }
}

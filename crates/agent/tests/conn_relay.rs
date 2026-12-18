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
    rpc::{TaskTurn, TaskTurnModel, TaskTurnTarget},
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

struct Guest(String);

impl Instances for Guest {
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
        })
        .await
        .unwrap();
    assert_eq!(accepted.thread_id, "review-thread");
    mock.abort();
}

// A fake Station for the first turn of a task: it lists the task checkout's project, launches
// the thread and accepts the first prompt, or refuses either as the Conn Server does
// (`conn-mcp` `transport.rs`: an `OrchestratorMcpFailure` in one JSON text item, with an
// optional `task_refusal`).

/// Fixed Station text for a model refusal (`conn-mcp` `task_refusal.rs`).
const MODEL_TEXT: &str = "The Conn Server cannot run the task's model on its provider instance. Choose a model the instance lists as available.";
/// Fixed Station text for an effort refusal.
const EFFORT_TEXT: &str = "The Conn Server does not accept the task's reasoning effort for its model. Choose an effort the model lists as available.";
/// A synthetic private marker in the prompt, the model and the Station's legacy message. It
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

struct Station {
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

impl Station {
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

async fn station(
    axum::extract::State(station): axum::extract::State<std::sync::Arc<Station>>,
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
    station
        .calls
        .lock()
        .unwrap()
        .push((name.clone(), arguments.clone()));
    let reply = match name.as_str() {
        "conn_project_list" => Reply::Result(success(json!({
            "projects": [{"id": "project-1", "workspaceRoot": "/srv/workspace"}],
            "nextCursor": null
        }))),
        "conn_thread_configure" if arguments.get("modelSelection").is_none() => {
            Reply::Result(success(json!({
                "threadId": arguments["threadId"],
                "modelSelection": station.saved.lock().unwrap().clone()
            })))
        }
        "conn_thread_configure" => match station.configure.lock().unwrap().clone() {
            Some(refusal) => refusal,
            None => {
                station.save(&arguments["modelSelection"]);
                Reply::Result(success(json!({"sequence": 1})))
            }
        },
        "conn_thread_launch" => {
            let id = arguments["clientRequestId"].as_str().unwrap().to_owned();
            if station.launched.lock().unwrap().contains(&id) {
                let Reply::Result(mut result) = launched() else {
                    unreachable!()
                };
                result["structuredContent"]["modelSelection"] =
                    station.saved.lock().unwrap().clone();
                Reply::Result(result)
            } else {
                match next(&station.launch) {
                    Reply::Result(mut result) if result["isError"] == false => {
                        let saved = station.save(&arguments["modelSelection"]);
                        station.launched.lock().unwrap().push(id);
                        result["structuredContent"]["modelSelection"] = saved;
                        Reply::Result(result)
                    }
                    other => other,
                }
            }
        }
        "conn_thread_send" => {
            let reply = next(&station.send);
            let accepted = match &reply {
                Reply::Result(result) => result["isError"] == false,
                // A lost acknowledgement: Conn accepted the prompt, its answer never arrived.
                Reply::Status(status) => status.is_server_error(),
                _ => false,
            };
            let id = arguments["clientRequestId"].as_str().unwrap().to_owned();
            let mut delivered = station.delivered.lock().unwrap();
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
    if station.sse {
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

/// Runs `turns` against `station` with one relay.
async fn turns(
    station: &std::sync::Arc<Station>,
    turns: Vec<TaskTurn>,
) -> Vec<Result<orbit_proto::rpc::TaskTurnReply, String>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = Relay::new(
        Guest(format!("http://{}", listener.local_addr().unwrap())),
        "/srv/workspace",
    )
    .unwrap();
    let app = Router::new()
        .route("/mcp", post(self::station))
        .with_state(station.clone());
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
    let station = Station::new(sse, vec![launch], vec![send]);
    let [result] = turns(&station, vec![new_turn(uuid::Uuid::new_v4())])
        .await
        .try_into()
        .unwrap();
    (result.unwrap_err(), station.names())
}

const GENERIC_LAUNCH: &str = "conn.prompt_refused: Conn refused conn_thread_launch";
const GENERIC_SEND: &str = "conn.prompt_refused: Conn refused conn_thread_send";
const LAUNCHED: [&str; 2] = ["conn_project_list", "conn_thread_launch"];
const SENT: [&str; 3] = [
    "conn_project_list",
    "conn_thread_launch",
    "conn_thread_send",
];

#[tokio::test]
async fn task_refusal_a_refused_launch_relays_the_station_model_refusal_and_sends_no_prompt() {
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
async fn task_refusal_a_refused_launch_over_sse_relays_the_station_effort_refusal() {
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
async fn task_refusal_an_idle_launch_then_a_refused_first_send_relays_the_station_effort_refusal() {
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
    let station = Station::new(
        true,
        vec![launched()],
        vec![refused("model_refused", MODEL_TEXT)],
    );
    let [result] = turns(
        &station,
        vec![TaskTurn {
            instance_id: 7,
            request_id: uuid::Uuid::new_v4(),
            target: TaskTurnTarget::Existing {
                thread_id: "task-thread".into(),
            },
            prompt: format!("Follow up. {PRIVATE}"),
        }],
    )
    .await
    .try_into()
    .unwrap();
    assert_eq!(
        result.unwrap_err(),
        format!("tasks.model_refused: {MODEL_TEXT}")
    );
    assert_eq!(station.names(), ["conn_thread_send"]);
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

/// Old Stations, the generic `invalid_request` code, unknown codes, malformed markers and
/// other failure shapes all take the generic failure, never the Station's legacy text.
#[tokio::test]
async fn task_refusal_unmarked_unknown_and_malformed_refusals_take_the_generic_failure() {
    let text = |value: Value| json!({"content": [{"type": "text", "text": value.to_string()}], "isError": true});
    let raw = |text: &str| json!({"content": [{"type": "text", "text": text}], "isError": true});
    let marker = json!({"code": "model_refused", "message": MODEL_TEXT});
    let replies = [
        // An old Station: legacy `code` and `message` only, even with the generic code.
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
/// Station answers with its accepted run without delivering the prompt again. A retried
/// refused launch gets the same refusal and sends no prompt.
#[tokio::test]
async fn task_refusal_retries_are_idempotent_after_a_lost_acknowledgement() {
    let request = uuid::Uuid::new_v4();
    let station = Station::new(
        false,
        vec![launched()],
        vec![
            Reply::Status(StatusCode::BAD_GATEWAY),
            Reply::Result(sent()),
        ],
    );
    let results = turns(&station, vec![new_turn(request), new_turn(request)]).await;
    assert_eq!(
        results[0].as_ref().unwrap_err(),
        "conn.request_failed: Conn returned HTTP 502 Bad Gateway"
    );
    let accepted = results[1].as_ref().unwrap();
    assert_eq!(
        (accepted.thread_id.as_str(), accepted.run_id.as_str()),
        ("task-thread", "run:task-thread:1")
    );
    assert_eq!(*station.delivered.lock().unwrap(), [request.to_string()]);
    let calls = station.calls.lock().unwrap().clone();
    for (name, arguments) in calls
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "conn_thread_launch" | "conn_thread_send"))
    {
        assert_eq!(arguments["clientRequestId"], request.to_string(), "{name}");
    }

    let station = Station::new(
        true,
        vec![refused("effort_refused", EFFORT_TEXT)],
        vec![Reply::Result(sent())],
    );
    let results = turns(&station, vec![new_turn(request), new_turn(request)]).await;
    for result in results {
        assert_eq!(
            result.unwrap_err(),
            format!("tasks.effort_refused: {EFFORT_TEXT}")
        );
    }
    assert!(
        !station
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
    let station = Station::new(
        false,
        vec![launched()],
        vec![
            refused("model_refused", MODEL_TEXT),
            refused("model_refused", MODEL_TEXT),
            Reply::Result(sent()),
        ],
    );
    let results = turns(&station, vec![on(&x), on(&y), on(&x)]).await;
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
        station.names(),
        [
            "conn_project_list",
            "conn_thread_launch",
            "conn_thread_send",
            // Y: the replayed launch is still on X.
            "conn_project_list",
            "conn_thread_launch",
            "conn_thread_configure",
            "conn_thread_configure",
            "conn_thread_send",
            // Back to X: the thread now holds Y, so X is configured again.
            "conn_project_list",
            "conn_thread_launch",
            "conn_thread_configure",
            "conn_thread_configure",
            "conn_thread_send",
        ]
    );
    let calls = station.calls.lock().unwrap().clone();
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
        *station.saved.lock().unwrap(),
        json!({"instanceId": "claudeAgent", "model": "claude-opus-5-5",
               "options": [{"id": "driverEffort", "value": "medium"}]})
    );
    for (name, arguments) in calls
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "conn_thread_launch" | "conn_thread_send"))
    {
        assert_eq!(arguments["clientRequestId"], request.to_string(), "{name}");
    }
    assert_eq!(*station.delivered.lock().unwrap(), [request.to_string()]);

    // An unchanged retry of the refused launch needs no configure.
    let station = Station::new(
        true,
        vec![launched()],
        vec![refused("model_refused", MODEL_TEXT), Reply::Result(sent())],
    );
    let results = turns(&station, vec![on(&x), on(&x)]).await;
    assert!(results[0].is_err());
    results[1].as_ref().unwrap();
    assert!(
        !station
            .names()
            .iter()
            .any(|name| name == "conn_thread_configure")
    );
}

#[tokio::test]
async fn task_refusal_an_accepted_first_turn_is_dispatched() {
    for sse in [false, true] {
        let station = Station::new(sse, vec![launched()], vec![Reply::Result(sent())]);
        let [result] = turns(&station, vec![new_turn(uuid::Uuid::new_v4())])
            .await
            .try_into()
            .unwrap();
        let accepted = result.unwrap();
        assert_eq!(accepted.run_id, "run:task-thread:1");
        assert_eq!(station.names(), SENT);
    }
}

/// Runs one turn against a Station that accepts the launch and the prompt. Returns the result
/// and the tool calls the Station saw.
async fn one_turn_on(
    station: std::sync::Arc<Station>,
    turn: TaskTurn,
) -> (
    Result<orbit_proto::rpc::TaskTurnReply, String>,
    Vec<(String, Value)>,
) {
    let [result] = turns(&station, vec![turn]).await.try_into().unwrap();
    let calls = station.calls.lock().unwrap().clone();
    (result, calls)
}

async fn one_turn(
    turn: TaskTurn,
) -> (
    Result<orbit_proto::rpc::TaskTurnReply, String>,
    Vec<(String, Value)>,
) {
    one_turn_on(
        Station::new(false, vec![launched()], vec![Reply::Result(sent())]),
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
        // A custom instance ID: the Conn Server maps the effort by its driver, not the Technician.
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
/// default effort. The Technician sees the saved selection still holds them and refuses the turn:
/// the effort as an effort refusal, a selection without effort as a model refusal.
#[tokio::test]
async fn model_selection_an_older_station_that_ignores_the_selection_is_refused() {
    let station = Station::new(false, vec![launched()], vec![Reply::Result(sent())]);
    station.old.store(true, std::sync::atomic::Ordering::SeqCst);
    let (result, calls) = one_turn_on(
        station,
        new_turn_on(model("codex-work", "gpt-5.5", Some("high"))),
    )
    .await;
    assert_eq!(
        result.unwrap_err(),
        "tasks.effort_refused: The Conn Server did not apply the task's reasoning effort. Update the Conn Server."
    );
    assert!(calls.iter().all(|(name, _)| name != "conn_thread_send"));

    // Without an effort the model is still unchecked: refused as a model refusal.
    let station = Station::new(false, vec![launched()], vec![Reply::Result(sent())]);
    station.old.store(true, std::sync::atomic::Ordering::SeqCst);
    let (result, calls) =
        one_turn_on(station, new_turn_on(model("codex-work", "gpt-5.5", None))).await;
    assert_eq!(
        result.unwrap_err(),
        "tasks.model_refused: The Conn Server did not check the task's model. Update the Conn Server."
    );
    assert!(calls.iter().all(|(name, _)| name != "conn_thread_send"));
}

/// The same for `Configure`: an older Conn Server leaves `exact` in the saved selection.
#[tokio::test]
async fn model_selection_an_older_station_that_ignores_a_configure_is_refused() {
    for effort in [None, Some("low")] {
        let station = Station::new(false, vec![launched()], vec![Reply::Result(sent())]);
        station.old.store(true, std::sync::atomic::Ordering::SeqCst);
        let (result, calls) = one_turn_on(
            station,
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
async fn model_selection_a_refused_configure_relays_the_station_refusal_and_sends_nothing() {
    // A Station that refuses `conn_thread_configure` with a marked effort refusal.
    let station = Station::new(false, vec![launched()], vec![Reply::Result(sent())]);
    station
        .configure
        .lock()
        .unwrap()
        .replace(refused("effort_refused", EFFORT_TEXT));
    let (result, _) = one_turn_on(
        station.clone(),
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
    assert_eq!(station.names(), ["conn_thread_configure"]);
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

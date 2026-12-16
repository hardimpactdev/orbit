use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use orbit_agent::conn_relay::{Access, Instances, Relay, Session};
use orbit_proto::{
    conn::ReceiptFile,
    rpc::{TaskTurn, TaskTurnTarget},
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

    async fn receipt_names(&self, _: u64) -> Result<Vec<String>, String> {
        panic!("submission lists no receipts")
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

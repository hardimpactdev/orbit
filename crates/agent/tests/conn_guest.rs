//! A task turn through a guest's server CLI: the session the relay opens is issued by the CLI with prompt scopes, and
//! its token is the bearer of the Conn call. The same path serves a macOS clone, where the CLI runs through the VM.

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use orbit_agent::conn_guest::{Guest, GuestInstances};
use orbit_agent::conn_relay::Relay;
use orbit_proto::{
    conn::ReceiptFile,
    instance::AgentHomeFile,
    rpc::{TaskTurn, TaskTurnTarget},
};
use serde_json::{Value, json};
use zeroize::Zeroizing;

struct FakeGuest {
    origin: String,
    synced: Arc<Mutex<Vec<AgentHomeFile>>>,
}

impl Guest for FakeGuest {
    fn origin(&self, instance: u64) -> Result<String, String> {
        assert_eq!(instance, 7);
        Ok(self.origin.clone())
    }

    fn running_origin(&self, instance: u64) -> Result<String, String> {
        self.origin(instance)
    }

    fn cli(&self, instance: u64, args: &[&str]) -> Result<Zeroizing<String>, String> {
        assert_eq!(instance, 7);
        assert_eq!(&args[..3], ["auth", "session", "issue"]);
        assert_eq!(self.synced.lock().unwrap().len(), 1, "the files come first");
        assert!(
            args.windows(2)
                .any(|w| w == ["--scope", "orchestration:operate"])
        );
        Ok(Zeroizing::new(
            r#"{"sessionId":"0b9a4a9e-0c6a-4a5c-8a67-6d0f4f3a1c11","token":"guest-token"}"#.into(),
        ))
    }

    fn sync_home_files(
        &self,
        instance: u64,
        files: &[AgentHomeFile],
        _: Instant,
    ) -> Result<(), String> {
        assert_eq!(instance, 7);
        self.synced.lock().unwrap().extend_from_slice(files);
        Ok(())
    }

    fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
        ReceiptFile::Missing
    }
}

async fn mcp(headers: HeaderMap, Json(request): Json<Value>) -> Response {
    assert_eq!(headers["authorization"], "Bearer guest-token");
    match request["method"].as_str() {
        Some("initialize") => Response::builder()
            .header("mcp-session-id", "test-mcp")
            .body(Body::empty())
            .unwrap(),
        Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
        _ => Response::builder()
            .header("content-type", "text/event-stream")
            .body(Body::from(format!(
                "event: message\ndata: {}\n\n",
                json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "structuredContent": {
                    "threadId": "review-thread", "runId": "run:review-thread:2", "status": "queued"
                }}})
            )))
            .unwrap(),
    }
}

#[tokio::test]
async fn a_turn_uses_a_prompt_session_the_guests_cli_issued() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file = AgentHomeFile {
        path: ".orbit/orbit-receipt".into(),
        content: "#!".into(),
        executable: true,
    };
    let synced = Arc::<Mutex<Vec<AgentHomeFile>>>::default();
    let guest = FakeGuest {
        synced: synced.clone(),
        origin: format!("http://{}", listener.local_addr().unwrap()),
    };
    let mock = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/mcp", post(mcp)))
            .await
            .unwrap();
    });
    let instances = GuestInstances::new(guest);
    let relay = Relay::new(instances, "/srv/workspace").unwrap();
    let accepted = relay
        .task_turn(TaskTurn {
            instance_id: 7,
            request_id: uuid::Uuid::new_v4(),
            target: TaskTurnTarget::Existing {
                thread_id: "review-thread".into(),
            },
            prompt: "Review this commit".into(),
            agent_home_files: vec![file.clone()],
        })
        .await
        .unwrap();
    assert_eq!(accepted.thread_id, "review-thread");
    assert_eq!(*synced.lock().unwrap(), [file]);
    mock.abort();
}

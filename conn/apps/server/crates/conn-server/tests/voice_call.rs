//! `orchestration.startVoiceCall` end to end: two real WebSocket clients, the real method
//! table, scopes, engine and Codex session, and a scripted app-server. No model, no network.

#![expect(
    clippy::unwrap_used,
    clippy::missing_assert_message,
    reason = "integration test harness"
)]

use std::{path::PathBuf, sync::Arc, time::Duration};

use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
use conn_server::{
    AppState,
    auth::{STANDARD_SCOPES, SessionRequest},
    environment::Environment,
    methods::{self, Deps},
    router,
    table::MethodTable,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer-secret\r\n";

/// Answers each call with an SDP that names its thread.
const APP_SERVER: &str = r#"#!/bin/sh
emit() { printf '%s\n' "$1"; }
threads=0
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$0.stdin"
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\).*/\1/p')
  thread=$(printf '%s' "$line" | sed -n 's/.*"threadId":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) emit "{\"id\":$id,\"result\":{\"userAgent\":\"Conn/0.180.0 (x)\"}}" ;;
    *'"method":"initialized"'*) ;;
    *'"method":"config/read"'*) emit "{\"id\":$id,\"result\":{\"config\":{}}}" ;;
    *'"method":"thread/start"'*)
      threads=$((threads + 1))
      emit "{\"id\":$id,\"result\":{\"thread\":{\"id\":\"native$threads\",\"createdAt\":1,\"updatedAt\":2}}}" ;;
    *'"method":"thread/realtime/start"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"thread/realtime/sdp\",\"params\":{\"threadId\":\"$thread\",\"sdp\":\"v=0\\r\\ns=answer for $thread\\r\\n\"}}" ;;
    *'"method":"thread/realtime/stop"'*)
      emit "{\"id\":$id,\"result\":{}}"
      emit "{\"method\":\"thread/realtime/closed\",\"params\":{\"threadId\":\"$thread\"}}" ;;
    *'"id":'*) emit "{\"id\":$id,\"result\":{}}" ;;
  esac
done
"#;

struct Server {
    dir: PathBuf,
    url: String,
    env: Arc<Environment>,
    engine: Arc<SqliteEngine>,
}

impl Server {
    async fn start() -> Self {
        let dir = std::env::temp_dir().join(format!("conn-voice-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("codex");
        conn_support::test_util::executable(&binary, APP_SERVER).unwrap();
        let provider = Arc::new(conn_provider_codex::CodexProvider::new(
            "codex".into(),
            conn_provider_codex::CodexConfig {
                binary: binary.clone(),
                home_path: Some(dir.clone()),
                status_probe: false,
                model_manifest: conn_provider::testing::hub_catalog("codex", "synthetic"),
                ..Default::default()
            },
        ));
        let mut config = EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![ProjectConfig {
            title: "Project".into(),
            workspace_root: dir.to_string_lossy().into_owned(),
        }];
        config.providers = vec![provider];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        let env = Arc::new(
            Environment::load(&dir, Some("voice".into()), dir.clone(), Default::default()).unwrap(),
        );
        let deps = Deps {
            engine: Some(engine.clone()),
            ..Deps::default()
        };
        let mut table = MethodTable::new();
        methods::register_all(&mut table, &deps);
        let app = router(AppState {
            table: Arc::new(table),
            auth: env.auth.clone(),
            descriptor: env.subscribe_descriptor(),
            engine: Some(engine.clone()),
            deps,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "ws://{}/ws?orchestrationProtocol=2",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let server = Self {
            dir,
            url,
            env,
            engine,
        };
        for thread in ["one", "two"] {
            let create = json!({
                "type": "thread.create", "commandId": format!("create-{thread}"),
                "threadId": thread,
                "projectId": SqliteEngine::project_id_for(&server.dir.to_string_lossy()),
                "title": "Voice", "modelSelection": {"instanceId": "codex", "model": "synthetic"},
                "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
                "worktreePath": null, "createdBy": "user", "creationSource": "web",
            });
            server
                .engine
                .dispatch(conn_contract::from_json(create).unwrap())
                .await
                .unwrap();
        }
        server
    }

    async fn client(&self, scopes: &[&str]) -> Client {
        let session = self
            .env
            .auth
            .issue_session(SessionRequest {
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                label: None,
                subject: None,
                ttl_ms: 60_000,
            })
            .unwrap();
        let mut request = self.url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {}", session.token)).unwrap(),
        );
        Client(connect_async(request).await.unwrap().0)
    }

    fn wire(&self, method: &str) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("codex.stdin"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["method"] == method)
            .collect()
    }
}

struct Client(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
);

impl Client {
    async fn request(&mut self, id: i64, tag: &str, payload: Value) {
        let frame =
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []});
        self.0
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
    }

    async fn start(&mut self, id: i64, thread: &str) {
        self.request(
            id,
            "orchestration.startVoiceCall",
            json!({"threadId": thread, "offerSdp": OFFER}),
        )
        .await;
    }

    /// The next frame of request `id`; chunks are acknowledged and unwrapped to their items.
    async fn next(&mut self, id: i64) -> Value {
        loop {
            let message = timeout(Duration::from_secs(10), self.0.next())
                .await
                .expect("a frame within 10 s")
                .expect("the socket is open")
                .unwrap();
            let Message::Text(text) = message else {
                continue;
            };
            let frames: Value = serde_json::from_str(&text).unwrap();
            let frames = frames.as_array().cloned().unwrap_or_else(|| vec![frames]);
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0]["requestId"], id, "{frames:?}");
            if frames[0]["_tag"] == "Chunk" {
                let ack = json!({"_tag": "Ack", "requestId": id}).to_string();
                self.0.send(Message::Text(ack.into())).await.unwrap();
                let values = frames[0]["values"].as_array().unwrap();
                assert_eq!(values.len(), 1);
                return values[0].clone();
            }
            return frames[0]["exit"].clone();
        }
    }

    async fn silent(&mut self) -> bool {
        timeout(Duration::from_millis(200), self.0.next())
            .await
            .is_err()
    }
}

fn failure(exit: &Value) -> &Value {
    assert_eq!(exit["_tag"], "Failure", "{exit}");
    &exit["cause"][0]["error"]
}

/// Each connection has its own call, though both use the same request id. Neither sees or
/// stops the other's, and a lost connection ends its own only.
#[tokio::test]
async fn voice_owner_round_trip() {
    let server = Server::start().await;
    let mut a = server.client(STANDARD_SCOPES).await;
    let mut b = server.client(STANDARD_SCOPES).await;
    let mut reader = server.client(&["orchestration:read"]).await;

    reader.start(1, "one").await;
    let denied = reader.next(1).await;
    assert_eq!(failure(&denied)["_tag"], "EnvironmentAuthorizationError");
    assert_eq!(
        failure(&denied)["requiredPermission"],
        "orchestration:operate"
    );
    a.request(
        9,
        "orchestration.startVoiceCall",
        json!({"threadId": "one", "offerSdp": "v".repeat(65_537)}),
    )
    .await;
    let oversized = a.next(9).await;
    assert_eq!(oversized["_tag"], "Failure");
    assert!(
        oversized.to_string().len() < 400,
        "it does not quote the offer"
    );
    assert!(server.wire("thread/realtime/start").is_empty());

    a.start(1, "one").await;
    b.start(1, "two").await;
    let mut calls = Vec::new();
    for client in [&mut a, &mut b] {
        let accepted = client.next(1).await;
        assert_eq!(accepted["type"], "accepted");
        calls.push(accepted["callId"].clone());
    }
    assert_ne!(calls[0], calls[1]);
    let mut answers = Vec::new();
    for (client, call) in [(&mut a, &calls[0]), (&mut b, &calls[1])] {
        let answer = client.next(1).await;
        assert_eq!(
            (&answer["type"], &answer["callId"]),
            (&json!("answer"), call)
        );
        answers.push(answer["answerSdp"].as_str().unwrap().to_owned());
    }
    assert_ne!(answers[0], answers[1], "each call has its own answer");

    // A third start on a called thread, and a stop from the other connection.
    b.start(2, "one").await;
    let busy = b.next(2).await;
    assert_eq!(failure(&busy)["reason"], "busy");
    assert_eq!(failure(&busy)["retryable"], true);
    b.request(
        3,
        "orchestration.stopVoiceCall",
        json!({"threadId": "one", "callId": calls[0]}),
    )
    .await;
    assert_eq!(failure(&b.next(3).await)["reason"], "not_owner");
    assert!(a.silent().await && b.silent().await);
    assert!(server.wire("thread/realtime/stop").is_empty());

    // B's connection drops: only its call ends. A new connection finds the thread free, with
    // no trace of the old call.
    drop(b);
    timeout(Duration::from_secs(10), async {
        while server.wire("thread/realtime/stop").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the lost connection hangs up");
    assert!(a.silent().await);
    let mut b = server.client(STANDARD_SCOPES).await;
    assert!(b.silent().await, "nothing is replayed on a new connection");
    b.request(
        1,
        "orchestration.stopVoiceCall",
        json!({"threadId": "two", "callId": calls[1]}),
    )
    .await;
    assert_eq!(b.next(1).await["value"], json!({"stopping": false}));

    // A stops its own call and hears its end.
    a.request(
        2,
        "orchestration.stopVoiceCall",
        json!({"threadId": "one", "callId": calls[0]}),
    )
    .await;
    let mut stopped = (false, false);
    while stopped != (true, true) {
        let message = timeout(Duration::from_secs(10), a.0.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let Message::Text(text) = message else {
            continue;
        };
        let frame: Value = serde_json::from_str(&text).unwrap();
        let frame = if frame.is_array() {
            frame[0].clone()
        } else {
            frame
        };
        if frame["requestId"] == 2 {
            assert_eq!(frame["exit"]["value"], json!({"stopping": true}));
            stopped.0 = true;
        } else if frame["_tag"] == "Chunk" {
            assert_eq!(
                frame["values"],
                json!([{"type": "ended", "callId": calls[0], "reason": "hung_up"}])
            );
            stopped.1 = true;
        }
    }

    // No signaling is stored.
    server.engine.shutdown().await;
    for file in ["engine.sqlite", "engine.sqlite-wal"] {
        let bytes = std::fs::read(server.dir.join(file)).unwrap_or_default();
        for needle in ["ice-pwd", "answer for"] {
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                "{file}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&server.dir);
}

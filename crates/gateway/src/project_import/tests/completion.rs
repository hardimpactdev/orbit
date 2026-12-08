use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        TcpListener,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::mpsc,
    time::{self, Instant},
};

use super::{IntoResponse, OP, Server, StatusCode, get};
use crate::project_import::{
    apply::{Operation, OperationStatus},
    completion,
};

const SUBJECT: &str = "orbit.events.operation.updated";
const TEST_TIMEOUT: Duration = Duration::from_secs(8);

struct Peer {
    _reader: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    token: String,
    sid: String,
}

impl Peer {
    async fn accept(listener: &TcpListener) -> Self {
        let (socket, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = socket.into_split();
        let mut reader = BufReader::new(reader).lines();
        writer.write_all(b"INFO {\"server_id\":\"import-test\",\"version\":\"2.14.0\",\"proto\":1,\"max_payload\":1048576}\r\n").await.unwrap();
        let mut token = None;
        loop {
            let line = reader.next_line().await.unwrap().expect("NATS command");
            if let Some(connect) = line.strip_prefix("CONNECT ") {
                let connect: Value = serde_json::from_str(connect).unwrap();
                token = Some(
                    connect["auth_token"]
                        .as_str()
                        .expect("grant token")
                        .to_owned(),
                );
            } else if line == "PING" {
                writer.write_all(b"PONG\r\n").await.unwrap();
            } else if let Some(sid) = line.strip_prefix(&format!("SUB {SUBJECT} ")) {
                return Self {
                    _reader: reader,
                    writer,
                    token: token.expect("CONNECT before SUB"),
                    sid: sid.to_owned(),
                };
            }
        }
    }

    async fn publish_completion(&mut self) {
        let event = json!({"data": {"id": OP, "status": "succeeded"}}).to_string();
        let wire = format!("MSG {SUBJECT} {} {}\r\n{event}\r\n", self.sid, event.len());
        self.writer.write_all(wire.as_bytes()).await.unwrap();
    }
}

fn operation(status: &str) -> Value {
    json!({"id": OP, "status": status})
}

struct Gateway {
    server: Server,
    listener: TcpListener,
    finished: Arc<AtomicBool>,
    reads: mpsc::UnboundedReceiver<()>,
}

impl Gateway {
    async fn start(first_expiry: i64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        let finished = Arc::new(AtomicBool::new(false));
        let is_finished = finished.clone();
        let grants = AtomicUsize::new(0);
        let (read, reads) = mpsc::unbounded_channel();
        let server = Server::start(
            move |call| match (call.method.as_str(), call.uri.as_str()) {
                ("GET", "/api/v1/realtime") => {
                    get(json!({"url": url, "subject": "orbit.events.>"}))
                }
                ("POST", "/api/v1/realtime/auth") => {
                    let sequence = grants.fetch_add(1, Ordering::SeqCst);
                    let expires_at = if sequence == 0 {
                        first_expiry
                    } else {
                        Utc::now().timestamp() + 900
                    };
                    get(json!({"token": format!("grant-{sequence}"), "expires_at": expires_at}))
                }
                ("GET", path) if path == format!("/api/v1/operations/{OP}") => {
                    let status = if is_finished.load(Ordering::SeqCst) {
                        "succeeded"
                    } else {
                        "running"
                    };
                    read.send(()).unwrap();
                    get(operation(status))
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            },
        )
        .await;
        Self {
            server,
            listener,
            finished,
            reads,
        }
    }

    fn follow(&self) -> tokio::task::JoinHandle<anyhow::Result<Operation>> {
        let http = self.server.http();
        let running = serde_json::from_value(operation("running")).unwrap();
        tokio::spawn(async move { completion::follow(&http, running).await })
    }

    async fn read(&mut self) {
        self.reads.recv().await.expect("Operation status read");
    }
}

async fn after_expiry(expires_at: i64) {
    let remaining_ms = expires_at * 1000 - Utc::now().timestamp_millis();
    let delay = Duration::from_millis(remaining_ms.max(0).try_into().unwrap());
    time::sleep_until(Instant::now() + delay).await;
}

#[tokio::test]
async fn import_completes_after_the_first_grant_expires() {
    time::timeout(TEST_TIMEOUT, async {
        let expires_at = Utc::now().timestamp() + 4;
        let mut gateway = Gateway::start(expires_at).await;
        let follow = gateway.follow();
        let first = Peer::accept(&gateway.listener).await;
        assert_eq!(first.token, "grant-0");
        gateway.read().await;

        let mut renewed = Peer::accept(&gateway.listener).await;
        assert_eq!(renewed.token, "grant-1");
        assert!(Utc::now().timestamp() < expires_at, "renewed before expiry");
        gateway.read().await;
        after_expiry(expires_at).await;
        gateway.finished.store(true, Ordering::SeqCst);
        renewed.publish_completion().await;

        let done = follow.await.unwrap().unwrap();
        assert!(done.status == OperationStatus::Succeeded);
        gateway.read().await;
    })
    .await
    .expect("import should finish across grant expiry");
}

#[tokio::test]
async fn import_reads_completion_missed_during_a_disconnect() {
    time::timeout(TEST_TIMEOUT, async {
        let mut gateway = Gateway::start(Utc::now().timestamp() + 900).await;
        let follow = gateway.follow();
        let first = Peer::accept(&gateway.listener).await;
        gateway.read().await;

        drop(first);
        gateway.finished.store(true, Ordering::SeqCst);
        let _reconnected = Peer::accept(&gateway.listener).await;

        let done = follow.await.unwrap().unwrap();
        assert!(done.status == OperationStatus::Succeeded);
        gateway.read().await;
        assert!(
            gateway.reads.try_recv().is_err(),
            "one read after reconnect"
        );
    })
    .await
    .expect("reconnect should find completion without an event");
}

#[tokio::test]
async fn import_reconnect_never_presents_an_expired_grant() {
    time::timeout(TEST_TIMEOUT, async {
        let expires_at = Utc::now().timestamp() + 4;
        let mut gateway = Gateway::start(expires_at).await;
        let follow = gateway.follow();
        let first = Peer::accept(&gateway.listener).await;
        assert_eq!(first.token, "grant-0");
        gateway.read().await;

        drop(first);
        after_expiry(expires_at).await;
        gateway.finished.store(true, Ordering::SeqCst);
        let reconnected = Peer::accept(&gateway.listener).await;
        assert_eq!(reconnected.token, "grant-1", "expired grant was reused");
        let done = follow.await.unwrap().unwrap();
        assert!(done.status == OperationStatus::Succeeded);
    })
    .await
    .expect("reconnect should authenticate with a fresh grant");
}

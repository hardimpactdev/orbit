//! A scripted fake Conn Server for reconnect and withdrawal tests on Tokio's paused clock.
//!
//! Every TCP connection the client opens is one visit and is counted, whatever happens to it.
//! The Conn Server plays the next scripted [`Visit`]; once the script runs out it refuses with
//! `503`, so a client that keeps trying is still counted and still gets nothing. It runs on the
//! test's own runtime: on a current-thread runtime with a paused clock, loopback I/O is ready
//! before the clock may advance, so the script runs in a fixed order.
#![allow(
    dead_code,
    reason = "each test file that includes this uses a different part of it"
)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use conn_ws::{Exit, FromClient, FromServer, encode_server_frame};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// What the Conn Server does with one connection.
#[derive(Debug, Clone)]
pub(crate) enum Visit {
    /// Refuses the WebSocket handshake with `status` and a Hub-style error `code`.
    Refuse(u16, &'static str),
    /// Accepts and answers every request and ping until the client leaves.
    Serve,
    /// Accepts, then closes with `code` and `reason` when the first request arrives, without
    /// answering it.
    CloseOnRequest(u16, &'static str),
    /// Accepts, then drops the TCP socket when the first request arrives (a crash or a dropped
    /// network path).
    DropOnRequest,
}

/// Conn Server's close when it withdraws a live session's access.
pub(crate) const ACCESS_REVOKED: Visit = Visit::CloseOnRequest(1008, "access revoked");
/// Conn Server's close on a graceful restart (RFC 6455 `1012 Service Restart`).
pub(crate) const SERVICE_RESTART: Visit = Visit::CloseOnRequest(1012, "service restart");
/// Conn Server's refusal when the Hub withdrew this device's access.
pub(crate) const NODE_ACCESS_REQUIRED: Visit = Visit::Refuse(403, "node_access.required");
/// Conn Server's refusal of a bearer it does not (or no longer) know.
pub(crate) const UNAUTHORIZED: Visit = Visit::Refuse(401, "auth.invalid_token");

/// The request tag the tests send to prove a session answers.
pub(crate) const PROBE: &str = "server.getConfig";

#[derive(Default)]
struct Shared {
    script: Mutex<VecDeque<Visit>>,
    visits: AtomicUsize,
    bearers: Mutex<Vec<String>>,
    answered: AtomicUsize,
}

/// A running fake Conn Server. Dropping it leaves the listener task running until the test ends.
#[derive(Clone)]
pub(crate) struct ConnServer {
    pub(crate) url: url::Url,
    shared: Arc<Shared>,
}

impl ConnServer {
    /// Binds a loopback listener and starts playing `script`.
    pub(crate) async fn start(script: impl IntoIterator<Item = Visit>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|err| panic!("bind: {err}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|err| panic!("addr: {err}"));
        let shared = Arc::new(Shared {
            script: Mutex::new(script.into_iter().collect()),
            ..Shared::default()
        });
        let serving = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                serving.visits.fetch_add(1, Ordering::SeqCst);
                let visit = lock(&serving.script)
                    .pop_front()
                    .unwrap_or(Visit::Refuse(503, "conn_server.unscripted"));
                tokio::spawn(play(tcp, visit, Arc::clone(&serving)));
            }
        });
        Self {
            url: url::Url::parse(&format!("http://{addr}"))
                .unwrap_or_else(|err| panic!("url: {err}")),
            shared,
        }
    }

    /// Appends visits to the script.
    pub(crate) fn then(&self, visits: impl IntoIterator<Item = Visit>) {
        lock(&self.shared.script).extend(visits);
    }

    /// Connections the client opened so far, refused ones included.
    pub(crate) fn visits(&self) -> usize {
        self.shared.visits.load(Ordering::SeqCst)
    }

    /// The bearer each handshake carried, in order.
    pub(crate) fn bearers(&self) -> Vec<String> {
        lock(&self.shared.bearers).clone()
    }

    /// Requests the Conn Server answered.
    pub(crate) fn answered(&self) -> usize {
        self.shared.answered.load(Ordering::SeqCst)
    }

    /// Visits still scripted.
    pub(crate) fn left(&self) -> usize {
        lock(&self.shared.script).len()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn play(tcp: TcpStream, visit: Visit, shared: Arc<Shared>) {
    let refusal = match &visit {
        Visit::Refuse(status, code) => Some((*status, *code)),
        _ => None,
    };
    let seen = Arc::clone(&shared);
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback returns its own ErrorResponse"
    )]
    let callback = move |request: &Request, response: Response| {
        let bearer = request
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default()
            .to_owned();
        lock(&seen.bearers).push(bearer);
        match refusal {
            Some((status, code)) => {
                let body = json!({ "error": { "code": code, "message": code } }).to_string();
                let mut refused = ErrorResponse::new(Some(body));
                *refused.status_mut() =
                    http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::FORBIDDEN);
                Err(refused)
            }
            None => Ok(response),
        }
    };
    let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, callback).await else {
        return;
    };
    while let Some(Ok(message)) = ws.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let Ok(frames) = conn_ws::decode_client_message(&text) else {
            continue;
        };
        for frame in frames {
            match (frame, &visit) {
                (FromClient::Ping, _) => {
                    if !send(&mut ws, &FromServer::Pong).await {
                        return;
                    }
                }
                (FromClient::Request(_), Visit::CloseOnRequest(code, reason)) => {
                    let _ = ws
                        .close(Some(CloseFrame {
                            code: CloseCode::from(*code),
                            reason: (*reason).into(),
                        }))
                        .await;
                    // Read until the client answers the close or leaves.
                    while let Some(Ok(_)) = ws.next().await {}
                    return;
                }
                (FromClient::Request(_), Visit::DropOnRequest) => return,
                (FromClient::Request(request), _) => {
                    shared.answered.fetch_add(1, Ordering::SeqCst);
                    let reply = FromServer::Exit {
                        request_id: request.id.clone(),
                        exit: Exit::success(json!({ "tag": request.tag })),
                    };
                    if !send(&mut ws, &reply).await {
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

async fn send(ws: &mut WebSocketStream<TcpStream>, frame: &FromServer) -> bool {
    ws.send(Message::Text(encode_server_frame(frame).into()))
        .await
        .is_ok()
}

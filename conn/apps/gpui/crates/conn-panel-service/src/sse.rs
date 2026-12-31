//! `GET /conn/events`: one session's server-sent event streams.
//!
//! A stream belongs to the session, not to a shell: it stays open while no shell is attached,
//! and the shell's events reach it again after the next `AttachSession`, which also sends a
//! recovery snapshot. Each stream starts with the session's `connection` and
//! `orbit.tasks.status` as they are now, whether the shell last set them with a configuration or
//! pushed them as an event ([`record`]). It sends `: keepalive` every [`KEEPALIVE`], and ends when
//! a write takes longer than [`WRITE_TIMEOUT`], the page leaves, or the session loses the page's
//! admission.

use conn_panel_service_proto::{OrbitTasksStatus, SessionConfig, SseEvent, SseEventName};
use serde::Deserialize as _;
use serde_json::json;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// Streams one session serves at once.
pub(crate) const MAX_STREAMS: usize = 8;
/// The interval of keepalive comments.
pub(crate) const KEEPALIVE: Duration = Duration::from_secs(20);
/// The longest one event may take to write.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Events waiting for one slow stream; one more ends it.
const STREAM_QUEUE: usize = 256;

#[derive(Debug)]
struct Client {
    id: u64,
    origin: Option<String>,
    events: mpsc::Sender<SseEvent>,
}

/// A session's open streams.
#[derive(Debug, Default)]
pub(crate) struct SseHub {
    clients: Mutex<(u64, Vec<Client>)>,
}

/// A registered stream: its events, and its slot, freed on drop.
pub(crate) struct Registration<'a> {
    hub: &'a SseHub,
    id: u64,
    pub(crate) events: mpsc::Receiver<SseEvent>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut clients = self
            .hub
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        clients.1.retain(|client| client.id != self.id);
    }
}

impl SseHub {
    /// A slot for a stream from `origin`; `None` when [`MAX_STREAMS`] are open.
    pub(crate) fn register(&self, origin: Option<String>) -> Option<Registration<'_>> {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if clients.1.len() >= MAX_STREAMS {
            return None;
        }
        clients.0 += 1;
        let id = clients.0;
        let (events, receiver) = mpsc::channel(STREAM_QUEUE);
        clients.1.push(Client { id, origin, events });
        Some(Registration {
            hub: self,
            id,
            events: receiver,
        })
    }

    /// Sends `event` to every stream; a stream that cannot keep up is ended.
    pub(crate) fn push(&self, event: &SseEvent) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        clients
            .1
            .retain(|client| client.events.try_send(event.clone()).is_ok());
    }

    /// Ends every stream whose page lost its admission (`keep` is `false` for its origin).
    pub(crate) fn retain(&self, keep: impl Fn(Option<&str>) -> bool) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        clients.1.retain(|client| keep(client.origin.as_deref()));
    }
}

/// `connection` with `{"connected": connected}`.
pub(crate) fn connection_event(connected: bool) -> SseEvent {
    SseEvent {
        name: SseEventName::Connection,
        data: json!({ "connected": connected }),
    }
}

/// `orbit.tasks.status` with `{"status": status}`.
pub(crate) fn status_event(status: OrbitTasksStatus) -> SseEvent {
    SseEvent {
        name: SseEventName::OrbitTasksStatus,
        data: json!({ "status": status.as_str() }),
    }
}

/// Takes the session state `event` tells into `config`; whether that changed it. Every other
/// event, and one whose data is not that state, changes nothing.
pub(crate) fn record(event: &SseEvent, config: &mut SessionConfig) -> bool {
    match event.name {
        SseEventName::Connection => event.data["connected"]
            .as_bool()
            .is_some_and(|now| std::mem::replace(&mut config.upstream_connected, now) != now),
        SseEventName::OrbitTasksStatus => OrbitTasksStatus::deserialize(&event.data["status"])
            .is_ok_and(|now| std::mem::replace(&mut config.orbit_tasks_status, now) != now),
        _ => false,
    }
}

/// What a re-attached session's streams get: the state now, and "reload the lists".
pub(crate) fn recovery_events(connected: bool, status: OrbitTasksStatus) -> [SseEvent; 4] {
    [
        connection_event(connected),
        status_event(status),
        SseEvent {
            name: SseEventName::OrbitTasksInvalidation,
            data: json!({ "kind": "list" }),
        },
        SseEvent {
            name: SseEventName::OrbitPullRequestsInvalidation,
            data: json!({ "kind": "list" }),
        },
    ]
}

async fn write(stream: &mut tokio::net::tcp::WriteHalf<'_>, bytes: &[u8]) -> bool {
    matches!(
        tokio::time::timeout(WRITE_TIMEOUT, stream.write_all(bytes)).await,
        Ok(Ok(()))
    )
}

/// Serves one admitted stream until it ends: the head, `initial`, then the session's events.
pub(crate) async fn serve(
    stream: &mut TcpStream,
    cors: &str,
    initial: &[SseEvent],
    mut registration: Registration<'_>,
) {
    let (mut reader, mut writer) = stream.split();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-transform\r\nConnection: close\r\n{cors}\r\n"
    );
    if !write(&mut writer, head.as_bytes()).await {
        return;
    }
    for event in initial {
        if !write(&mut writer, &event.to_wire()).await {
            return;
        }
    }
    let mut keepalive = tokio::time::interval(KEEPALIVE);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    keepalive.tick().await;
    let mut scratch = [0u8; 64];
    loop {
        tokio::select! {
            event = registration.events.recv() => {
                // `None`: the session ended the stream.
                let Some(event) = event else { break };
                if !write(&mut writer, &event.to_wire()).await {
                    break;
                }
            }
            read = reader.read(&mut scratch) => {
                if matches!(read, Ok(0) | Err(_)) {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if !write(&mut writer, b": keepalive\n\n").await {
                    break;
                }
            }
        }
    }
    let _ = writer.shutdown().await;
}

//! Live logs: `instance:logs` and `process:logs` with `follow=true` stream over one HTTP response, from the transport that
//! reaches the node when the log opens ([`crate::presence::Presence::transport`]). A log never changes to the other one.
//!
//! On the message bus ([`over_bus`]) each is one live log of the node (`node.<node>.log`), which the node ends when the Hub
//! leaves it. A client that reads slowly slows the source down. One that takes nothing for [`STALL`] loses the log, as what
//! waits for it takes room on the Hub's connection to the bus and on the node's: the Hub follows at most [`MAX_FOLLOWS`] at once,
//! and [`MAX_NODE_FOLLOWS`] of one node. A log that breaks off, because the node or the bus went away, ends with a `log.ended` of
//! the Hub's own.
//!
//! On NATS the Hub keeps every node's open streams here. Opening, renewing and closing a stream sends the node its whole list
//! (`log.streams_apply`); while a stream is open its relay sends the list again every [`RENEW`], since the agent ends
//! every stream after 60 seconds without one. The agent publishes each stream's frames on `<prefix>.logs.<node>.<stream>`;
//! the relay redacts them again against the stored environment values and writes one JSON frame per line
//! (`application/x-ndjson`). A `log.ended` frame, or the client closing the response, ends the stream. So does a move of the node
//! ([`moved`]), to the bus or from its name to its identity on NATS ([`crate::node_wire`]): its agent publishes nothing for the
//! stream any more where the relay listens, and nobody would tell.
//!
//! Replaces Orbit's log-stream leases (`OpenLogStreamAction`, `RenewLogStreamAction`, `CloseLogStreamAction`): the HTTP
//! response is the lease, so there are no log-stream endpoints.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::StreamExt as _;
use orbit_bus_client::Error;
use orbit_bus_client::client::LogReader;
use orbit_bus_client::link::{CONNECTION_WINDOW, STREAM_WINDOW};
use orbit_bus_proto::{code, fleet};
use orbit_proto::action;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::bus_link::HUB_WINDOW;
use crate::bus_orders::reason;
use crate::node_id::NodeId;
use crate::presence::Transport;
use crate::{AppState, api::ApiError, operations, redact};

/// How often an open stream's list is sent again; the agent ends every stream after 60 s without one.
pub const RENEW: Duration = Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
    1
} else {
    15
});
/// The live logs the Hub follows over the message bus at once. All of them may stand still, and the rest of its connection
/// goes on.
pub const MAX_FOLLOWS: usize = 16;
const _: () = assert!(MAX_FOLLOWS * STREAM_WINDOW < HUB_WINDOW);
/// Those of one node. Its agent sends all of them, and every answer to a call, over one connection to the bus, which has less room
/// than the Hub's.
pub const MAX_NODE_FOLLOWS: usize = 6;
const _: () = assert!(MAX_NODE_FOLLOWS * STREAM_WINDOW < CONNECTION_WINDOW);
/// How long a client may take none of its log.
const STALL: Duration = Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
    6
} else {
    30
});
/// How long a node may take to open a log over the message bus, or to refuse it.
const OPEN: Duration = Duration::from_secs(if cfg!(any(test, feature = "test-fixtures")) {
    3
} else {
    30
});

/// How long [`moved`] waits before it reads the records again after it could not.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// The streams that are open over NATS, and the room for logs over the message bus.
#[derive(Clone, Default)]
pub struct Streams {
    /// Of every node, under who it was on NATS when the stream opened, as the stream's frames come from that one alone: token → stream
    /// id → the stream's entry in `log.streams_apply`.
    open: Arc<Mutex<HashMap<String, BTreeMap<String, Value>>>>,
    /// How many logs of each node the Hub follows over the message bus.
    follows: Arc<Mutex<HashMap<NodeId, usize>>>,
}

/// The room of one log over the message bus. Dropped, it is free again.
struct Slot {
    streams: Streams,
    node: NodeId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut follows = self.streams.follows();
        if let Some(count) = follows.get_mut(&self.node) {
            *count -= 1;
            if *count == 0 {
                follows.remove(&self.node);
            }
        }
    }
}

struct Viewer {
    streams: Streams,
    token: String,
    id: String,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.streams.remove(&self.token, &self.id);
    }
}

impl Streams {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, BTreeMap<String, Value>>) -> T) -> T {
        f(&mut self.open.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn follows(&self) -> MutexGuard<'_, HashMap<NodeId, usize>> {
        self.follows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Room for one more log of the node `id`, called `node`, over the message bus.
    fn slot(&self, id: NodeId, node: &str) -> Result<Slot, ApiError> {
        let mut follows = self.follows();
        let of_node = follows.get(&id).copied().unwrap_or_default();
        let full = if of_node >= MAX_NODE_FOLLOWS {
            format!("The Hub follows {MAX_NODE_FOLLOWS} live logs of node {node} already.")
        } else if follows.values().sum::<usize>() >= MAX_FOLLOWS {
            format!("The Hub follows {MAX_FOLLOWS} live logs already.")
        } else {
            follows.insert(id, of_node + 1);
            return Ok(Slot {
                streams: self.clone(),
                node: id,
            });
        };
        Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "log.limit",
            format!("{full} Close one and try again."),
        ))
    }

    fn add(&self, token: &str, id: &str, entry: Value) {
        self.with(|m| {
            m.entry(token.to_owned())
                .or_default()
                .insert(id.to_owned(), entry)
        });
    }

    fn remove(&self, token: &str, id: &str) {
        self.with(|m| {
            if let Some(streams) = m.get_mut(token) {
                streams.remove(id);
                if streams.is_empty() {
                    m.remove(token);
                }
            }
        });
    }

    /// The whole list of the node that is `token` on NATS, as `log.streams_apply` takes it.
    pub fn list(&self, token: &str) -> Vec<Value> {
        self.with(|m| {
            m.get(token)
                .map(|s| s.values().cloned().collect())
                .unwrap_or_default()
        })
    }
}

/// Returns once a stream of `node` over NATS, where the node was `token` when it opened, has no source any more: the node is on the
/// message bus, whatever NATS has, or its agent gave the token up for the node's identity. A node that is away for a moment has not
/// moved, and neither has one whose agent only learned its identity: it may still come back as it was. Nor has one that got
/// another name.
async fn moved(state: &AppState, node: NodeId, token: &str) {
    let mut reached = state.presence.changes();
    let mut wires = state.wires.changes();
    let mut renames = state.presence.renames();
    loop {
        let name = match crate::db::node_wire::of_id(node).await {
            Ok(Some(wire)) if wire.token().as_deref() == Some(token) => wire.name,
            Ok(_) => return,
            Err(error) => {
                tracing::warn!(%error, %node, "cannot read who the node of a live log is on NATS");
                tokio::time::sleep(LOOK_AGAIN).await;
                continue;
            }
        };
        // The records change with `wires` and `renames` alone, and presence changes far more often.
        loop {
            if state.presence.transport(&name) == Some(Transport::Bus) {
                return;
            }
            tokio::select! {
                () = change(&mut wires) => break,
                () = change(&mut renames) => break,
                () = change(&mut reached) => {}
            }
        }
    }
}

/// Returns with the next change, and never once nobody can make one any more.
async fn change(changes: &mut watch::Receiver<u64>) {
    if changes.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Sends the node that is `token` on NATS its whole list of open streams there. The list never goes anywhere else: not to the message
/// bus, and not to who the node became since.
async fn apply(state: &AppState, node: NodeId, token: &str) -> crate::operations::JobResult {
    let streams = state.log_streams.list(token);
    let name = crate::db::node_ids::name(node)
        .await
        .map_err(operations::db_err)?
        .ok_or_else(|| "the node is gone".to_owned())?;
    operations::send_action_over_nats(
        state,
        &name,
        token,
        action::LOG_STREAMS_APPLY,
        json!({"streams": streams}),
    )
    .await
}

/// A new stream id: 32 lowercase hex characters.
fn stream_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// What one agent frame becomes for the client: its JSON line with the log lines redacted, and whether it ends the
/// stream. None for a frame that is not JSON.
pub fn relay_frame(payload: &[u8], values: &[String]) -> Option<(String, bool)> {
    let mut frame: Value = serde_json::from_slice(payload).ok()?;
    if let Some(lines) = frame["data"]["lines"].as_array_mut() {
        for line in lines.iter_mut() {
            if let Some(text) = line.as_str() {
                *line = Value::String(redact::log_text(text, values));
            }
        }
    }
    let ended = frame["event"] == "log.ended";
    Some((format!("{frame}\n"), ended))
}

/// Opens a stream of `source` on `node` with its newest `lines` first and answers the response that carries it.
/// `failed` is the error code when the node refuses the stream or cannot be reached.
pub async fn follow(
    state: &AppState,
    node: &str,
    source: Value,
    lines: u32,
    values: Vec<String>,
    failed: &'static str,
) -> Result<Response, ApiError> {
    if state.presence.transport(node) == Some(Transport::Bus) {
        return over_bus(state, node, &source, lines, values, failed).await;
    }
    let id = stream_id();
    let token = crate::node_wire::token(node).await;
    let token = token.map_err(|error| {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        ApiError::new(unavailable, "node.unavailable", error.to_string())
    })?;
    // The log goes on under the node's identity when the node gets another name.
    let node_id = crate::db::node_ids::require(node).await?;
    let subject = orbit_proto::subject::log_stream(&state.subject_prefix, &token, &id);
    // Subscribed and flushed before the agent hears of the stream, so its first lines are not missed.
    let mut frames = state.nats.subscribe(subject).await.map_err(|e| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "node.unavailable",
            format!("NATS: {e}"),
        )
    })?;
    let flush_nats = {
        #[cfg(any(test, feature = "test-fixtures"))]
        {
            state.bus.agent().is_none()
        }
        #[cfg(not(any(test, feature = "test-fixtures")))]
        {
            true
        }
    };
    if flush_nats {
        state.nats.flush().await.map_err(|e| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "node.unavailable",
                format!("NATS: {e}"),
            )
        })?;
    }
    state.log_streams.add(
        &token,
        &id,
        json!({"id": id, "lines": lines, "source": source}),
    );
    let viewer = Viewer {
        streams: state.log_streams.clone(),
        token: token.clone(),
        id: id.clone(),
    };
    let out = tokio::select! {
        biased;
        () = moved(state, node_id, &token) => {
            let why = "the node just moved; try again";
            return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "node.unavailable", why));
        }
        out = apply(state, node_id, &token) => out,
    };
    let out =
        out.map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, failed, error.to_string()))?;
    if let Some(r) = out["refused"]
        .as_array()
        .and_then(|r| r.iter().find(|r| r["id"] == id.as_str()))
    {
        let reason = r["reason"].as_str().unwrap_or("unknown");
        if let Some(detail) = reason.strip_prefix("process.target_inactive: ") {
            return Err(ApiError::conflict("process.target_inactive", detail));
        }
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            failed,
            format!("the node refused the stream: {reason}"),
        ));
    }

    let (tx, rx) = mpsc::channel::<Bytes>(64);
    let relay = state.clone();
    let node = node.to_owned();
    laravel::task::spawn(async move {
        let mut renew = tokio::time::interval_at(tokio::time::Instant::now() + RENEW, RENEW);
        let relayed = async {
            loop {
                tokio::select! {
                    frame = frames.next() => {
                        let Some(frame) = frame else { break };
                        let Some((line, ended)) = relay_frame(&frame.payload, &values) else { continue };
                        if tx.send(Bytes::from(line)).await.is_err() || ended {
                            break;
                        }
                    }
                    _ = renew.tick() => {
                        if let Err(err) = apply(&relay, node_id, &token).await {
                            tracing::warn!(%err, %node, stream = %id, "log stream renew failed");
                        }
                    }
                    () = tx.closed() => break,
                }
            }
        };
        // Beside all of it: a client that does not read, or an order that nobody answers any more, holds up the relay.
        let moved = tokio::select! {
            biased;
            () = self::moved(&relay, node_id, &token) => true,
            () = relayed => false,
        };
        drop(viewer);
        if moved {
            // An agent that still has the stream ends it by itself, as nobody renews it.
            tracing::info!(%node, stream = %id, "a live log on NATS ended with the node's move");
            let _ = timeout(STALL, tx.send(broke_off(Some(&id)).into())).await;
            return;
        }
        // Nobody answers it any more once the node moved.
        let closed = tokio::select! {
            biased;
            () = self::moved(&relay, node_id, &token) => return,
            closed = apply(&relay, node_id, &token) => closed,
        };
        if let Err(err) = closed {
            tracing::warn!(%err, %node, stream = %id, "log stream close failed");
        }
    });
    Ok(answer(rx))
}

/// The last line of a log that ended without one of the node's own.
fn broke_off(stream: Option<&str>) -> String {
    let mut data = json!({"reason": "source_unavailable"});
    if let Some(stream) = stream {
        data["stream"] = stream.into();
    }
    format!("{}\n", json!({"event": "log.ended", "data": data}))
}

/// The response that carries `lines` until nobody sends one any more.
fn answer(lines: mpsc::Receiver<Bytes>) -> Response {
    let body = futures::stream::unfold(lines, |mut lines| async move {
        lines.recv().await.map(|b| (Ok::<_, Infallible>(b), lines))
    });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// Why the node opened no stream on the message bus: its own reason, or that it is away. The reason may quote what a command
/// printed, so it is redacted as the lines are.
fn refused(error: &Error, values: &[String], failed: &'static str) -> ApiError {
    let away = |why: &str| {
        let status = StatusCode::SERVICE_UNAVAILABLE;
        ApiError::new(status, "node.unavailable", format!("message bus: {why}"))
    };
    let Error::Refused(refusal) = error else {
        return away(reason(error));
    };
    let said = redact::log_text(&refusal.message, values);
    match refusal.code.as_str() {
        code::NO_SERVICE | code::SERVICE_LOST => away(reason(error)),
        "process.target_inactive" => ApiError::conflict("process.target_inactive", said),
        "log.limit" => ApiError::new(StatusCode::TOO_MANY_REQUESTS, "log.limit", said),
        _ => ApiError::new(
            StatusCode::BAD_GATEWAY,
            failed,
            format!("the node refused the stream: {said}"),
        ),
    }
}

/// [`follow`] over the message bus. Everything the log holds goes with its reader: the slot, the task and, over the bus, the
/// source on the node.
async fn over_bus(
    state: &AppState,
    node: &str,
    source: &Value,
    lines: u32,
    values: Vec<String>,
    failed: &'static str,
) -> Result<Response, ApiError> {
    let id = crate::db::node_ids::require(node).await?;
    let slot = state.log_streams.slot(id, node)?;
    let request = json!({"lines": lines, "source": source}).to_string();
    let subject = fleet::to_node(&id.to_string(), fleet::LOG);
    // The node answers a stream it opened with an empty frame first, so a refusal is this request's answer.
    let open = async {
        let mut log = state.bus_link.open_log(&subject, request.into()).await?;
        let opened = log.next().await?;
        Ok::<_, Error>((log, opened.is_some()))
    };
    let (log, opened) = timeout(OPEN, open)
        .await
        .map_err(|_| {
            let why = format!("node {node} did not answer within {}s", OPEN.as_secs());
            ApiError::new(StatusCode::BAD_GATEWAY, failed, why)
        })?
        .map_err(|error| refused(&error, &values, failed))?;
    let (lines, body) = mpsc::channel(1);
    if opened {
        let node = node.to_owned();
        laravel::task::spawn(async move {
            // Dropped the other way round: the log leaves the connections before another one takes its room.
            let _slot = slot;
            let mut log = log;
            // There is room only once the client took the line before, however quiet the source is.
            while let Ok(Ok(room)) = timeout(STALL, lines.reserve()).await {
                let next = tokio::select! {
                    next = next_line(&mut log, &node, &values) => next,
                    () = lines.closed() => None,
                };
                let Some((line, ended)) = next else { return };
                room.send(Bytes::from(line));
                if ended {
                    return;
                }
            }
        });
    }
    Ok(answer(body))
}

/// The next line for the client, and whether it is the last. A log that breaks off ends with a `log.ended` of the Hub's own, so
/// the client can tell it from one that is only quiet.
async fn next_line(log: &mut LogReader, node: &str, values: &[String]) -> Option<(String, bool)> {
    loop {
        match log.next().await {
            Ok(Some(frame)) => {
                if let Some(line) = relay_frame(&frame, values) {
                    return Some(line);
                }
            }
            Ok(None) => return None,
            Err(error) => {
                // Not what the node said: that may quote the log.
                tracing::info!(%node, why = reason(&error), "a live log broke off");
                return Some((broke_off(None), true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_list_holds_its_open_streams() {
        let s = Streams::default();
        s.add("a", "1", json!({"id": "1"}));
        s.add("a", "2", json!({"id": "2"}));
        s.add("b", "3", json!({"id": "3"}));
        assert_eq!(s.list("a"), [json!({"id": "1"}), json!({"id": "2"})]);
        s.remove("a", "1");
        assert_eq!(s.list("a"), [json!({"id": "2"})]);
        s.remove("a", "2");
        assert!(s.list("a").is_empty());
        assert_eq!(s.list("b").len(), 1);
    }

    #[test]
    fn stream_ids_are_32_lowercase_hex() {
        let id = stream_id();
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    #[test]
    fn frames_are_redacted_again_and_an_end_ends_the_stream() {
        let values = vec!["s3cr3t-value".to_owned()];
        let frame = json!({"event": "log.lines", "data": {"stream": "x", "sequence": 1,
            "lines": ["token=s3cr3t-value ok", "plain"], "dropped": 0, "skipped": 0}});
        let (line, ended) = relay_frame(frame.to_string().as_bytes(), &values).unwrap();
        assert!(!ended);
        assert!(line.ends_with('\n'));
        let back: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            back["data"]["lines"],
            json!(["token=[REDACTED] ok", "plain"])
        );
        let end =
            json!({"event": "log.ended", "data": {"stream": "x", "reason": "source_unavailable"}});
        assert!(relay_frame(end.to_string().as_bytes(), &values).unwrap().1);
        assert!(relay_frame(b"not json", &values).is_none());
    }

    #[test]
    fn a_nodes_reason_is_redacted_and_an_absent_node_is_unavailable() {
        let values = ["s3cr3t-value".to_owned()];
        let refuse = |code: &str| {
            let said = "https://u:pw@host failed: s3cr3t-value";
            let error = Error::Refused(orbit_bus_proto::Refusal::new(code, said));
            refused(&error, &values, "process.logs_failed")
        };
        for (code, answer) in [
            ("log.source_failed", "process.logs_failed"),
            ("process.target_inactive", "process.target_inactive"),
            ("log.limit", "log.limit"),
        ] {
            let error = refuse(code);
            assert_eq!(error.code, answer);
            assert!(error.message.contains("[REDACTED]"), "{error:?}");
            assert!(!error.message.contains("s3cr3t") && !error.message.contains("u:pw"));
        }
        for code in [code::NO_SERVICE, code::SERVICE_LOST] {
            let error = refuse(code);
            assert_eq!(error.code, "node.unavailable");
            assert_eq!(error.message, format!("message bus: {code}"));
        }
        let lost = refused(&Error::Lost("s3cr3t-value".into()), &values, "x");
        assert_eq!(lost.code, "node.unavailable");
        assert!(!lost.message.contains("s3cr3t"));
    }
}

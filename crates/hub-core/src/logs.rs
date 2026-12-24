//! Live logs: `instance:logs` and `process:logs` with `follow=true` stream over one HTTP response.
//!
//! The Gateway keeps every node's open streams here. Opening, renewing and closing a stream sends the node its whole list
//! (`log.streams_apply`); while a stream is open its relay sends the list again every [`RENEW`], since the agent ends
//! every stream after 60 seconds without one. The agent publishes each stream's frames on `<prefix>.logs.<node>.<stream>`;
//! the relay redacts them again against the stored environment values and writes one JSON frame per line
//! (`application/x-ndjson`). A `log.ended` frame, or the client closing the response, ends the stream.
//!
//! Replaces Orbit's log-stream leases (`OpenLogStreamAction`, `RenewLogStreamAction`, `CloseLogStreamAction`): the HTTP
//! response is the lease, so there are no log-stream endpoints.

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use futures::StreamExt as _;
use orbit_proto::action;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{AppState, api::ApiError, operations, redact};

/// How often an open stream's list is sent again; the agent ends every stream after 60 s without one.
pub const RENEW: Duration = Duration::from_secs(15);

/// The open streams of every node: node → stream id → the stream's entry in `log.streams_apply`.
#[derive(Clone, Default)]
pub struct Streams(Arc<Mutex<HashMap<String, BTreeMap<String, Value>>>>);

struct Viewer {
    streams: Streams,
    node: String,
    id: String,
}

impl Drop for Viewer {
    fn drop(&mut self) {
        self.streams.remove(&self.node, &self.id);
    }
}

impl Streams {
    fn with<T>(&self, f: impl FnOnce(&mut HashMap<String, BTreeMap<String, Value>>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn add(&self, node: &str, id: &str, entry: Value) {
        self.with(|m| {
            m.entry(node.to_owned())
                .or_default()
                .insert(id.to_owned(), entry)
        });
    }

    fn remove(&self, node: &str, id: &str) {
        self.with(|m| {
            if let Some(streams) = m.get_mut(node) {
                streams.remove(id);
                if streams.is_empty() {
                    m.remove(node);
                }
            }
        });
    }

    /// The node's whole list, as `log.streams_apply` takes it.
    pub fn list(&self, node: &str) -> Vec<Value> {
        self.with(|m| {
            m.get(node)
                .map(|s| s.values().cloned().collect())
                .unwrap_or_default()
        })
    }
}

/// Sends the node its whole list of open streams.
async fn apply(state: &AppState, node: &str) -> crate::operations::JobResult {
    let streams = state.log_streams.list(node);
    operations::send_action(
        state,
        node,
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
    let id = stream_id();
    let subject = orbit_proto::subject::log_stream(&state.subject_prefix, node, &id);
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
        node,
        &id,
        json!({"id": id, "lines": lines, "source": source}),
    );
    let viewer = Viewer {
        streams: state.log_streams.clone(),
        node: node.to_owned(),
        id: id.clone(),
    };
    let out = apply(state, node)
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, failed, error.to_string()))?;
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
                    if let Err(err) = apply(&relay, &node).await {
                        tracing::warn!(%err, %node, stream = %id, "log stream renew failed");
                    }
                }
                () = tx.closed() => break,
            }
        }
        drop(viewer);
        if let Err(err) = apply(&relay, &node).await {
            tracing::warn!(%err, %node, stream = %id, "log stream close failed");
        }
    });
    let body = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, Infallible>(b), rx))
    });
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(body),
    )
        .into_response())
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
}

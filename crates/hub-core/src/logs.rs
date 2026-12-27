//! Live logs: `instance:logs` and `process:logs` with `follow=true` stream over one HTTP response.
//!
//! Each is one live log of the node on the message bus. The node sends the stream's frames, and this redacts them again
//! against the stored environment values and writes one JSON frame per line (`application/x-ndjson`). A `log.ended` frame, or
//! the client closing the response, ends the stream at its source. A client that reads slowly slows the source down, and one that
//! takes nothing for [`STALL`] loses the log: what waits for it takes room on the Hub's one connection to the bus.

use std::convert::Infallible;
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use orbit_bus_client::Error;
use orbit_bus_client::client::LogReader;
use orbit_bus_client::link::STREAM_WINDOW;
use orbit_bus_proto::{code, fleet};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::{AppState, api::ApiError, bus_link::HUB_WINDOW, redact};

/// The live logs the Hub follows at once. All of them may stand still, and the rest of its connection goes on.
pub const MAX_FOLLOWS: usize = 16;
const _: () = assert!(MAX_FOLLOWS * STREAM_WINDOW < HUB_WINDOW);
/// How long a client may take none of its log.
const STALL: Duration = if cfg!(any(test, feature = "test-fixtures")) {
    Duration::from_secs(6)
} else {
    Duration::from_secs(30)
};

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

/// Why the node opened no stream: its own reason, or that it is away. The reason may quote what a command printed, so it is
/// redacted as the lines are.
fn refused(error: &Error, values: &[String], failed: &'static str) -> ApiError {
    match error {
        Error::Refused(refusal) if refusal.code == "process.target_inactive" => ApiError::conflict(
            "process.target_inactive",
            redact::log_text(&refusal.message, values),
        ),
        Error::Refused(refusal) if refusal.code == code::NO_SERVICE => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "node.unavailable",
            "the node is not connected",
        ),
        Error::Refused(refusal) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            failed,
            format!(
                "the node refused the stream: {}",
                redact::log_text(&refusal.message, values)
            ),
        ),
        other => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "node.unavailable",
            other.to_string(),
        ),
    }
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
    let slot = state.bus.follow_slot().ok_or_else(|| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "log.limit",
            format!("The Hub follows {MAX_FOLLOWS} live logs already. Close one and try again."),
        )
    })?;
    let request = json!({"lines": lines, "source": source}).to_string();
    let mut log = state
        .bus
        .open_log(&fleet::to_node(node, fleet::LOG), request.into())
        .await
        .map_err(|error| refused(&error, &values, failed))?;
    // The node answers a stream it opened with an empty frame first, so a refusal is this request's answer.
    let opened = log
        .next()
        .await
        .map_err(|error| refused(&error, &values, failed))?;
    let (lines, body) = mpsc::channel(1);
    if opened.is_some() {
        laravel::task::spawn(async move {
            let _slot = slot;
            // There is room only once the client took the line before, however quiet the source is.
            while let Ok(Ok(room)) = timeout(STALL, lines.reserve()).await {
                let next = tokio::select! {
                    next = next_line(&mut log, &values) => next,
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
    let body = futures::stream::unfold(body, |mut body| async {
        let line = body.recv().await?;
        Some((Ok::<_, Infallible>(line), body))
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

/// The next line for the client, and whether it is the last. A log that breaks off ends with a `log.ended` of its own, so
/// the client can tell it from one that is only quiet.
async fn next_line(log: &mut LogReader, values: &[String]) -> Option<(String, bool)> {
    loop {
        match log.next().await {
            Ok(Some(frame)) => {
                if let Some(line) = relay_frame(&frame, values) {
                    return Some(line);
                }
            }
            Ok(None) => return None,
            Err(error) => {
                tracing::info!(%error, "a live log broke off");
                let end = json!({"event": "log.ended", "data": {"reason": "source_unavailable"}});
                return Some((format!("{end}\n"), true));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_nodes_reason_is_redacted() {
        let values = ["s3cr3t-value".to_owned()];
        for code in ["log.source_failed", "process.target_inactive"] {
            let reason = "https://u:pw@host failed: s3cr3t-value";
            let error = Error::Refused(orbit_bus_proto::Refusal::new(code, reason));
            let answer = format!("{:?}", refused(&error, &values, "process.logs_failed"));
            assert!(answer.contains("[REDACTED]"), "{answer}");
            assert!(
                !answer.contains("s3cr3t-value") && !answer.contains("u:pw"),
                "{answer}"
            );
        }
    }
}

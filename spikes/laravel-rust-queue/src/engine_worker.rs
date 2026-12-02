//! PHP is the machine bus subscriber. These routes exist only on the private worker socket.
use std::os::unix::fs::MetadataExt;

use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use orbit_executor_core::receipt::Line;
use serde::Deserialize;
use serde_json::{Value, json};

pub async fn local_plans() -> Result<Json<Value>, StatusCode> {
    let store = std::fs::metadata(super::var("DB_DATABASE", "gateway.sqlite"))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Json(json!({
        "plans": [crate::local_operation::METRICS_EXPORTER],
        "receipt_plans": [crate::worker_known_hosts::PLAN],
        "signer_sha256": super::engine::signing_key().ok().map(|key|
            crate::worker_known_hosts::sha256(key.verifying_key().as_bytes())),
        "store": {"device": store.dev(), "inode": store.ino()},
    })))
}

#[derive(Deserialize)]
pub struct Event {
    subject: Subject,
    operation: i64,
}

#[derive(Deserialize)]
enum Subject {
    #[serde(rename = "orbit.engine.start")]
    Start,
    #[serde(rename = "orbit.engine.deadline")]
    Deadline,
}

#[derive(Deserialize)]
pub struct NodeReceipt {
    /// PHP takes the node from the authenticated receipt subject.
    node: i64,
    line: serde_json::Value,
}

pub async fn event(Json(event): Json<Event>) -> StatusCode {
    if event.operation <= 0 {
        return StatusCode::BAD_REQUEST;
    }
    let deadline = matches!(event.subject, Subject::Deadline);
    let response = settled(super::engine::advance(event.operation, deadline).await);
    if std::env::var_os("SPIKE_TRACE_ENGINE_DELIVERIES").is_some() {
        let subject = if deadline { "orbit.engine.deadline" } else { "orbit.engine.start" };
        eprintln!("engine-delivery {}", json!([subject, event.operation, response.as_u16()]));
    }
    response
}

pub async fn receipt(Json(receipt): Json<NodeReceipt>) -> Response {
    if receipt.node <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(line) = serde_json::from_value::<Line>(receipt.line) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error":{"code":"engine.receipt_invalid"}})),
        )
            .into_response();
    };
    let operation = line.operation().map(str::to_owned);
    let status = settled(super::engine::on_receipt(receipt.node, line).await);
    if std::env::var_os("SPIKE_TRACE_ENGINE_DELIVERIES").is_some() {
        eprintln!("engine-delivery {}", serde_json::json!(["receipt", receipt.node, operation, status.as_u16()]));
    }
    status.into_response()
}

fn settled(result: laravel::Result<()>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(error) => {
            tracing::error!(%error, "engine transition failed; subscriber must redeliver");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

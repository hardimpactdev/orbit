//! PHP is the machine bus subscriber. These routes exist only on the private worker socket.
use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use orbit_executor_core::receipt::Line;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Event {
    subject: Subject,
    operation: i64,
    sleep: Option<crate::instance_sleep::Deadline>,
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
    message_id: Option<String>,
    sleep_operation: Option<i64>,
}

pub async fn event(Json(event): Json<Event>) -> StatusCode {
    if event.operation <= 0 {
        return StatusCode::BAD_REQUEST;
    }
    if let Some(sleep) = event.sleep {
        return settled(crate::instance_sleep::advance(event.operation, sleep.journal).await);
    }
    settled(
        super::engine::advance(event.operation, matches!(event.subject, Subject::Deadline)).await,
    )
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
    if let Some(operation) = receipt.sleep_operation {
        return settled(
            crate::instance_sleep::receive(
                operation,
                receipt.node,
                receipt.message_id.as_deref(),
                line,
            )
            .await,
        )
        .into_response();
    }
    settled(super::engine::on_receipt(receipt.node, line).await).into_response()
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

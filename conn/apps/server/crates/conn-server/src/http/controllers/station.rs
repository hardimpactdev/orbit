//! Authenticated Station snapshots for both Node and Instance servers.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

use super::{app_state, no_store};

pub async fn status() -> Response {
    let state = match app_state().await {
        Ok(state) => state,
        Err(response) => return response,
    };
    let descriptor = state.descriptor.borrow();
    let Some(environment_id) = descriptor.get("environmentId").and_then(|id| id.as_str()) else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let (started, started_at) = crate::serve::process_start();
    no_store(
        Json(json!({
            "status": "ok",
            "version": env!("CARGO_PKG_VERSION"),
            "uptimeSeconds": started.elapsed().as_secs(),
            "startedAt": started_at,
            "environmentId": environment_id,
        }))
        .into_response(),
    )
}

pub async fn activity() -> Response {
    let state = match app_state().await {
        Ok(state) => state,
        Err(response) => return response,
    };
    let Some(engine) = state.engine else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(counts) = engine.activity().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    no_store(
        Json(json!({
            "activeThreads": counts.active_threads,
            "runningTurns": counts.running_turns,
            "queuedWork": counts.queued_work,
            "activeSessions": counts.active_sessions,
        }))
        .into_response(),
    )
}

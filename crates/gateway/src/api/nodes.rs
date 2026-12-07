//! Node routes.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use chrono::Utc;
use orbit_omega_proto::ONLINE_WINDOW_SECS;
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, data};
use crate::{AppState, db, operations};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/nodes", get(list))
        .route("/nodes/{name}/actions", post(run_action))
}

async fn list(State(state): State<AppState>) -> ApiResult {
    let nodes = db::list_nodes(&state.db.lock().unwrap())?;
    let now = Utc::now();
    let nodes: Vec<_> = nodes
        .into_iter()
        .map(|n| {
            let online = (now - n.last_seen).num_seconds() < ONLINE_WINDOW_SECS;
            json!({"name": n.name, "version": n.version, "last_seen": n.last_seen, "online": online})
        })
        .collect();
    Ok(data(nodes))
}

#[derive(Deserialize)]
struct ActionBody {
    kind: String,
    #[serde(default)]
    params: serde_json::Value,
}

async fn run_action(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<ActionBody>,
) -> ApiResult {
    if !db::node_exists(&state.db.lock().unwrap(), &name)? {
        return Err(ApiError::not_found(format!("node {name} not found")));
    }
    let op = operations::run(&state, &name, &body.kind, body.params).await?;
    Ok(data(op))
}

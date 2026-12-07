//! Gateway routes.

use axum::{Router, extract::State, routing::get};
use chrono::{TimeDelta, Utc};
use orbit_omega_proto::ONLINE_WINDOW_SECS;
use serde_json::json;

use super::{ApiResult, data};
use crate::{AppState, db};

pub fn routes() -> Router<AppState> {
    Router::new().route("/gateway/status", get(status))
}

async fn status(State(state): State<AppState>) -> ApiResult {
    let now = Utc::now();
    let online_since = now - TimeDelta::seconds(ONLINE_WINDOW_SECS);
    let (database_ok, nodes) = {
        let conn = state.db.lock().unwrap();
        let counts = db::node_counts(&conn, online_since);
        (db::ping(&conn).is_ok() && counts.is_ok(), counts.ok())
    };
    let nats_connected = state.nats.connection_state() == async_nats::connection::State::Connected;
    Ok(data(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": state.started_at,
        "uptime_secs": (now - state.started_at).num_seconds(),
        "nats_connected": nats_connected,
        "database_ok": database_ok,
        "nodes": nodes.map(|(total, online)| json!({"total": total, "online": online})),
    })))
}

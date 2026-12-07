//! Gateway routes.

use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::{ApiResult, data};
use crate::{AppState, db};

pub fn routes(route: &mut Router) {
    route.get("/gateway/status", status);
}

async fn status(state: Inject<AppState>) -> ApiResult {
    let now = Utc::now();
    let (database_ok, nodes) = {
        let seens = db::node_last_seens().await;
        let ok = db::ping().await.is_ok() && seens.is_ok();
        let counts = seens.ok().map(|rows| {
            let total = rows.len() as i64;
            let online = rows
                .into_iter()
                .filter(|seen| state.agents.liveness(*seen, now).is_online())
                .count() as i64;
            (total, online)
        });
        (ok, counts)
    };
    let nats_connected = state.nats.connection_state() == async_nats::connection::State::Connected;
    let heartbeat_subscriber = state.agents.subscriber_status(now);
    Ok(data(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": state.started_at,
        "uptime_secs": (now - state.started_at).num_seconds(),
        "nats_connected": nats_connected,
        "database_ok": database_ok,
        "heartbeat_subscriber": heartbeat_subscriber,
        "nodes": nodes.map(|(total, online)| json!({"total": total, "online": online})),
    })))
}

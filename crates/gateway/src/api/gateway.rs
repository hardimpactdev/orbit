//! Gateway routes.

use chrono::Utc;
use laravel::container::Inject;
use serde_json::json;

use super::{ApiResult, data};
use crate::{AppState, db};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("gateway:status", "/gateway/status", status);
}

async fn status(state: Inject<AppState>) -> ApiResult {
    let now = Utc::now();
    let (database_ok, nodes) = {
        let names = db::node_names().await;
        let ok = db::ping().await.is_ok() && names.is_ok();
        let counts = names.ok().map(|rows| {
            let total = rows.len() as i64;
            let online = rows
                .into_iter()
                .filter(|name| state.presence.is_online(name))
                .count() as i64;
            (total, online)
        });
        (ok, counts)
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

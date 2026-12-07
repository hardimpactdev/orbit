//! Reports node state and events to the Gateway: the heartbeat, and read-only facts the Gateway asks for through
//! actions (`tool.scan`, `tool.manager_list`).

pub mod packages;

pub mod websocket_runtime;

use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::{HEARTBEAT_INTERVAL_SECS, Heartbeat};
use serde_json::Value;

use crate::executor::Context;

/// Refuses params on a read that takes none.
fn no_params(kind: &str, params: &Value) -> Result<(), String> {
    match params {
        Value::Null => Ok(()),
        Value::Object(map) if map.is_empty() => Ok(()),
        _ => Err(format!("{kind}.invalid: this action takes no params")),
    }
}

/// `tool.scan`.
pub fn tool_scan(ctx: &Context, params: &Value) -> Result<Value, String> {
    no_params("tool", params)?;
    Ok(packages::scan(&ctx.roles.opt()))
}

/// `tool.manager_list`.
pub fn tool_manager_list(ctx: &Context, params: &Value) -> Result<Value, String> {
    no_params("tool", params)?;
    Ok(packages::managers(&ctx.roles.opt()))
}

/// Publishes a heartbeat to `subject` every `HEARTBEAT_INTERVAL_SECS` seconds.
pub async fn run(
    client: async_nats::Client,
    subject: String,
    node: String,
    started_at: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    loop {
        tick.tick().await;
        let hb = Heartbeat {
            node: node.clone(),
            version: crate::VERSION.into(),
            started_at,
            sent_at: Utc::now(),
        };
        if let Err(err) = client
            .publish(subject.clone(), serde_json::to_vec(&hb)?.into())
            .await
        {
            tracing::warn!(%err, "heartbeat publish failed");
        }
    }
}

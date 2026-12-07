//! Reports node state and events to the Gateway.

pub mod websocket_runtime;

use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::{HEARTBEAT_INTERVAL_SECS, Heartbeat};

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

//! Records agent heartbeats in the `nodes` table.

use chrono::Utc;
use futures::StreamExt;
use orbit_omega_proto::{Heartbeat, subject};

use crate::{AppState, db};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let mut sub = state.nats.subscribe(subject::heartbeat_all()).await?;
    while let Some(msg) = sub.next().await {
        let hb: Heartbeat = match serde_json::from_slice(&msg.payload) {
            Ok(hb) => hb,
            Err(err) => {
                tracing::warn!(subject = %msg.subject, %err, "bad heartbeat");
                continue;
            }
        };
        // The subject names the node; never trust a payload that claims another one.
        if msg.subject.as_str() != subject::heartbeat(&hb.node) {
            tracing::warn!(subject = %msg.subject, node = %hb.node, "heartbeat node does not match subject");
            continue;
        }
        // last_seen uses the Gateway's clock so node clock skew cannot mark a node online.
        let res = db::upsert_node(&state.db.lock().unwrap(), &hb.node, &hb.version, Utc::now());
        if let Err(err) = res {
            tracing::error!(%err, node = %hb.node, "store heartbeat");
        }
    }
    anyhow::bail!("heartbeat subscription ended")
}

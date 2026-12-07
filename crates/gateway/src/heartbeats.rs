//! Records agent heartbeats for known nodes in the `nodes` table.

use chrono::Utc;
use futures::StreamExt;
use orbit_proto::{Heartbeat, subject};

use crate::{AppState, db};

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let mut sub = state
        .nats
        .subscribe(subject::heartbeat_all(&state.subject_prefix))
        .await?;
    while let Some(msg) = sub.next().await {
        let hb: Heartbeat = match serde_json::from_slice(&msg.payload) {
            Ok(hb) => hb,
            Err(err) => {
                tracing::warn!(subject = %msg.subject, %err, "bad heartbeat");
                continue;
            }
        };
        // The subject names the node; never trust a payload that claims another one.
        if msg.subject.as_str() != subject::heartbeat(&state.subject_prefix, &hb.node) {
            tracing::warn!(subject = %msg.subject, node = %hb.node, "heartbeat node does not match subject");
            continue;
        }
        // last_seen uses the Gateway's clock so node clock skew cannot mark a node online.
        // Nodes join through node:add only; a heartbeat from an unknown name is ignored.
        let res =
            db::record_heartbeat(&state.db.lock().unwrap(), &hb.node, &hb.version, Utc::now());
        match res {
            Ok(true) => {}
            Ok(false) => tracing::debug!(node = %hb.node, "heartbeat from unknown node ignored"),
            Err(err) => tracing::error!(%err, node = %hb.node, "store heartbeat"),
        }
    }
    anyhow::bail!("heartbeat subscription ended")
}

//! Records agent heartbeats for known nodes: `last_seen` and `version` in the `nodes` table, and
//! the newest heartbeat in memory ([`Agents`]) for what the agent Tool's swap reports.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use orbit_proto::{Heartbeat, ONLINE_WINDOW_SECS, seal, subject};

use crate::{
    AppState,
    db::{self, SealKeyRecord},
};

/// The newest heartbeat each known node sent: its runtime version, binary digest and last agent
/// swap. After a Gateway restart it fills again within one heartbeat interval. It also holds when
/// this Gateway began to take heartbeats, which decides when a silent node counts as offline.
#[derive(Clone, Default)]
pub struct Agents {
    newest: Arc<RwLock<HashMap<String, Heartbeat>>>,
    intake: Arc<OnceLock<DateTime<Utc>>>,
}

impl Agents {
    /// Agents whose heartbeat intake began at `at`.
    pub fn listening_since(at: DateTime<Utc>) -> Self {
        let agents = Self::default();
        agents.listening(at);
        agents
    }

    pub fn record(&self, heartbeat: Heartbeat) {
        self.newest
            .write()
            .unwrap()
            .insert(heartbeat.node.clone(), heartbeat);
    }

    pub fn newest(&self, node: &str) -> Option<Heartbeat> {
        self.newest.read().unwrap().get(node).cloned()
    }

    /// Notes that heartbeat intake began at `at`; a later call changes nothing.
    pub fn listening(&self, at: DateTime<Utc>) {
        let _ = self.intake.set(at);
    }

    /// Whether a node without a heartbeat in the online window is offline at `now`. Only after
    /// intake has run for the whole window: before that, a node's `last_seen` may be from before
    /// a Gateway restart and its next heartbeat may still come.
    pub fn settled(&self, now: DateTime<Utc>) -> bool {
        self.intake
            .get()
            .is_some_and(|at| now - *at >= TimeDelta::seconds(ONLINE_WINDOW_SECS))
    }
}

pub async fn run(state: AppState) -> anyhow::Result<()> {
    let mut sub = state
        .nats
        .subscribe(subject::heartbeat_all(&state.subject_prefix))
        .await?;
    state.agents.listening(Utc::now());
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
        // The seal key goes first: node add counts the node as joined at its first heartbeat, and
        // its first order must find the key.
        if !seal::contributory(&hb.seal_key) {
            tracing::warn!(node = %hb.node, "heartbeat with an unusable seal key ignored");
            continue;
        }
        match db::record_seal_key(&hb.node, &hb.seal_key).await {
            Ok(SealKeyRecord::Recorded) => tracing::info!(node = %hb.node, "seal key recorded"),
            Ok(SealKeyRecord::Different) => tracing::warn!(
                node = %hb.node,
                "heartbeat carries another seal key than the one recorded; orders stay sealed to the recorded key (issue new credentials to change it)"
            ),
            Ok(SealKeyRecord::Same | SealKeyRecord::Unknown) => {}
            Err(err) => tracing::error!(%err, node = %hb.node, "store seal key"),
        }
        // last_seen uses the Gateway's clock so node clock skew cannot mark a node online.
        // Nodes join through node:add only; a heartbeat from an unknown name is ignored.
        let res = db::record_heartbeat(&hb.node, &hb.version, Utc::now()).await;
        match res {
            Ok(true) => state.agents.record(hb),
            Ok(false) => tracing::debug!(node = %hb.node, "heartbeat from unknown node ignored"),
            Err(err) => tracing::error!(%err, node = %hb.node, "store heartbeat"),
        }
    }
    anyhow::bail!("heartbeat subscription ended")
}

//! Reports node state and events to the Gateway: the heartbeat, and read-only facts the Gateway asks for through
//! actions (`tool.scan`, `tool.manager_list`).

pub mod packages;
pub mod schedule_runs;
pub mod state;

pub mod websocket_runtime;

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::{HEARTBEAT_INTERVAL_SECS, Heartbeat, InstallRecord};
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

use crate::executor::agent_install::{self, Health, runtime};
use crate::executor::roles;

/// What every heartbeat carries about the agent itself; read once at start.
pub struct Facts {
    node: String,
    started_at: DateTime<Utc>,
    /// The agent's state folder: the health file and the install record live there.
    state: PathBuf,
    runtime_version: Option<String>,
    sha256: Option<String>,
    /// The public half of the node's seal key.
    seal_key: String,
}

impl Facts {
    pub fn read(
        node: &str,
        started_at: DateTime<Utc>,
        settings: &roles::Settings,
        seal_key: String,
    ) -> Self {
        let exe = Path::new(&settings.agent.path);
        let root = PathBuf::from(settings.agent_folder());
        Self {
            node: node.to_owned(),
            started_at,
            state: PathBuf::from(&settings.state),
            runtime_version: runtime::version_of(&root, exe),
            sha256: runtime::sha256_file(exe).ok(),
            seal_key,
        }
    }

    fn heartbeat(&self) -> Heartbeat {
        Heartbeat {
            node: self.node.clone(),
            version: crate::VERSION.into(),
            started_at: self.started_at,
            sent_at: Utc::now(),
            runtime_version: self.runtime_version.clone(),
            sha256: self.sha256.clone(),
            install: install_record(&self.state),
            seal_key: self.seal_key.clone(),
            features: orbit_proto::feature::ALL
                .iter()
                .map(|f| (*f).to_owned())
                .collect(),
        }
    }
}

fn install_record(state: &Path) -> Option<InstallRecord> {
    serde_json::from_slice(&std::fs::read(agent_install::record_path(state)).ok()?).ok()
}

/// Publishes a heartbeat to `subject` every `HEARTBEAT_INTERVAL_SECS` seconds. After each heartbeat
/// NATS took, it writes the health file an `agent.install` swap waits for.
pub async fn run(client: async_nats::Client, subject: String, facts: Facts) -> anyhow::Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    loop {
        tick.tick().await;
        let hb = facts.heartbeat();
        let sent = client
            .publish(subject.clone(), serde_json::to_vec(&hb)?.into())
            .await
            .map_err(|e| e.to_string());
        let sent = match sent {
            Ok(()) => client.flush().await.map_err(|e| e.to_string()),
            Err(e) => Err(e),
        };
        match sent {
            Ok(()) => {
                let health = Health {
                    pid: std::process::id(),
                    runtime_version: facts.runtime_version.clone(),
                    sent_at: hb.sent_at,
                };
                if let Err(err) =
                    agent_install::write_json(&agent_install::health_path(&facts.state), &health)
                {
                    tracing::warn!(%err, "health file write failed");
                }
            }
            Err(err) => tracing::warn!(%err, "heartbeat publish failed"),
        }
    }
}

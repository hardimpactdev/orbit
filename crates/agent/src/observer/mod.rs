//! Reports node state and events to the Gateway: the heartbeat in the presence bucket, and read-only facts the Gateway
//! asks for through a call (`tool.scan`) or an action (`tool.manager_list`).

pub(crate) mod conn;
mod dns;
mod kernel;
pub mod packages;
pub mod state;
mod time;

pub mod websocket_apps;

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

/// `tool.scan` (a call, [`orbit_proto::rpc::ToolScan`]).
pub fn tool_scan(ctx: &Context) -> orbit_proto::rpc::ToolScanReply {
    packages::scan(&ctx.roles.opt())
}

/// `tool.manager_list`.
pub fn tool_manager_list(ctx: &Context, params: &Value) -> Result<Value, String> {
    no_params("tool", params)?;
    Ok(packages::managers(&ctx.roles.opt()))
}

use crate::executor::roles;
use orbit_agent_tools::agent_install::{self, Health, runtime};

/// What every heartbeat and node state report carries about the agent itself; read once at start.
#[derive(Clone)]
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

    pub fn agent_state(&self) -> orbit_proto::state::AgentState {
        orbit_proto::state::AgentState {
            version: crate::VERSION.into(),
            started_at: self.started_at,
            runtime_version: self.runtime_version.clone(),
            sha256: self.sha256.clone(),
            install: install_record(&self.state),
            seal_key: self.seal_key.clone(),
        }
    }

    fn heartbeat(&self) -> Heartbeat {
        let agent = self.agent_state();
        Heartbeat {
            node: self.node.clone(),
            version: agent.version,
            started_at: agent.started_at,
            sent_at: Utc::now(),
            runtime_version: agent.runtime_version,
            sha256: agent.sha256,
            install: agent.install,
            seal_key: agent.seal_key,
        }
    }
}

fn install_record(state: &Path) -> Option<InstallRecord> {
    serde_json::from_slice(&std::fs::read(agent_install::record_path(state)).ok()?).ok()
}

/// Puts a heartbeat on the node's presence key subject `subject` every `HEARTBEAT_INTERVAL_SECS` seconds. After each
/// heartbeat the presence bucket stored, it writes the health file an `agent.install` swap waits for.
pub async fn run(js: async_nats::jetstream::Context, subject: String, facts: Facts) {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    loop {
        tick.tick().await;
        let hb = facts.heartbeat();
        let payload = match serde_json::to_vec(&hb) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(%err, "encode heartbeat");
                continue;
            }
        };
        match orbit_proto::kv::put(&js, subject.clone(), payload).await {
            Ok(()) => {
                let health = Health {
                    pid: std::process::id(),
                    runtime_version: facts.runtime_version.clone(),
                    sent_at: hb.sent_at,
                    sha256: facts.sha256.clone(),
                    exe: None,
                };
                if let Err(err) =
                    agent_install::write_json(&agent_install::health_path(&facts.state), &health)
                {
                    tracing::warn!(%err, "health file write failed");
                }
            }
            Err(err) => tracing::warn!(%err, "heartbeat put failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_state_and_heartbeat_carry_the_same_facts() {
        let dir = tempfile::tempdir().unwrap();
        let record = InstallRecord {
            id: uuid::Uuid::new_v4(),
            version: "v2".into(),
            previous: "v1".into(),
            outcome: orbit_proto::InstallOutcome::Installed,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        };
        agent_install::write_json(&agent_install::record_path(dir.path()), &record).unwrap();

        let facts = Facts {
            node: "n1".into(),
            started_at: Utc::now(),
            state: dir.path().to_path_buf(),
            runtime_version: Some("v2".into()),
            sha256: Some("b".repeat(64)),
            seal_key: "seal-pub".into(),
        };
        let state = facts.agent_state();
        let hb = facts.heartbeat();
        assert_eq!(state.version, hb.version);
        assert_eq!(state.started_at, hb.started_at);
        assert_eq!(state.runtime_version, hb.runtime_version);
        assert_eq!(state.sha256, hb.sha256);
        assert_eq!(state.install, hb.install);
        assert_eq!(state.install, Some(record));
        assert_eq!(state.seal_key, hb.seal_key);
    }
}

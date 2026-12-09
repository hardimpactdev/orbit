//! Reports node state and events to the Gateway: the heartbeat in the presence bucket, and read-only facts the Gateway
//! asks for through a call (`tool.scan`) or an action (`tool.manager_list`).

pub(crate) mod conn;
pub mod packages;
pub mod state;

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

/// Samples this Orbit's managed runtimes and the host they share.
pub(crate) async fn node_metrics(
    sampler: &std::sync::Arc<orbit_agent::node_metrics::Sampler>,
    settings: &roles::Settings,
) -> Result<orbit_proto::metrics::NodeMetrics, String> {
    use crate::executor::{processes::docker, roles::instances};
    use orbit_agent::node_metrics::Sources;
    use roles::runtime::Flavor::{Development, Production};

    sampler
        .sample(Sources {
            projects: [Development, Production]
                .into_iter()
                .map(|flavor| instances::project(settings, flavor))
                .collect(),
            pools: [Development, Production]
                .into_iter()
                .map(|flavor| instances::pool(settings, flavor))
                .collect(),
            docker_prefix: format!("{}-process-", settings.prefix),
            docker_labels: [
                (docker::MANAGED.to_owned(), "true".to_owned()),
                (docker::KIND.to_owned(), "process".to_owned()),
            ]
            .into(),
        })
        .await
}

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

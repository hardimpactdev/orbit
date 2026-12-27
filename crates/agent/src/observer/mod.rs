//! Reports the node's state to the Hub, writes the agent's health file, and reads facts the Hub asks
//! for through a call (`tool.scan`) or an action (`tool.manager_list`).

pub(crate) mod conn;
mod dns;
mod kernel;
pub mod packages;
pub mod state;
mod time;

pub mod websocket_apps;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_agent::bus::Bus;
use orbit_proto::{HEARTBEAT_INTERVAL_SECS, InstallOutcome, InstallRecord};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::Instant;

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

/// What the health file and every node state report carry about the agent itself; read once at start.
#[derive(Clone)]
pub struct Facts {
    started_at: DateTime<Utc>,
    /// The agent's state folder: the health file and the install record live there.
    state: PathBuf,
    runtime_version: Option<String>,
    sha256: Option<String>,
    /// The public half of the node's seal key.
    seal_key: String,
}

impl Facts {
    pub fn read(started_at: DateTime<Utc>, settings: &roles::Settings, seal_key: String) -> Self {
        let exe = Path::new(&settings.agent.path);
        let root = PathBuf::from(settings.agent_folder());
        Self {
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

    pub(crate) fn write_health(&self, sent_at: DateTime<Utc>) {
        let health = Health {
            pid: std::process::id(),
            runtime_version: self.runtime_version.clone(),
            sent_at,
            sha256: self.sha256.clone(),
            exe: None,
        };
        if let Err(err) =
            agent_install::write_json(&agent_install::health_path(&self.state), &health)
        {
            tracing::warn!(%err, "health file write failed");
        }
    }
}

fn install_record(state: &Path) -> Option<InstallRecord> {
    serde_json::from_slice(&std::fs::read(agent_install::record_path(state)).ok()?).ok()
}

/// Writes the agent's health file while the agent is on the message bus: a swap that runs in another process keeps the new
/// version only when it gets there. Once that swap is over, `changed` makes the observer tell the Hub at once.
pub async fn run(bus: Bus, facts: Facts, changed: Arc<Notify>) {
    let connected = bus.connected();
    run_with(facts, || *connected.borrow(), || changed.notify_one()).await;
}

async fn run_with(facts: Facts, connected: impl Fn() -> bool, ended: impl Fn()) {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    // Watch the swap's atomic rename only while a startup swap is pending, and bound the extra
    // reads if the helper never finishes.
    let watch_until = Instant::now() + Duration::from_secs(15);
    let mut pending = None;
    loop {
        tokio::select! {
            biased;
            _ = tick.tick() => {
                if connected() {
                    facts.write_health(Utc::now());
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)),
                if pending.is_some() && Instant::now() < watch_until => {}
        }
        let swapping = install_record(&facts.state)
            .filter(|record| record.outcome == InstallOutcome::Swapping)
            .map(|record| record.id);
        if pending.is_some() && swapping != pending {
            ended();
        }
        pending = swapping;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(state: &Path, outcome: InstallOutcome) -> (Facts, InstallRecord) {
        let record = InstallRecord {
            id: uuid::Uuid::new_v4(),
            version: "v2".into(),
            previous: "v1".into(),
            outcome,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        };
        agent_install::write_json(&agent_install::record_path(state), &record).unwrap();

        let facts = Facts {
            started_at: Utc::now(),
            state: state.to_path_buf(),
            runtime_version: Some("v2".into()),
            sha256: Some("b".repeat(64)),
            seal_key: "seal-pub".into(),
        };
        (facts, record)
    }

    #[tokio::test(start_paused = true)]
    async fn an_ended_swap_is_told_promptly_and_once() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, mut record) = fixture(dir.path(), InstallOutcome::Swapping);
        let ended = Arc::new(Notify::new());
        let told = Arc::clone(&ended);
        tokio::spawn(run_with(facts, || true, move || told.notify_one()));
        tokio::time::sleep(Duration::from_secs(6)).await;
        record.outcome = InstallOutcome::Installed;
        agent_install::write_json(&agent_install::record_path(dir.path()), &record).unwrap();
        let written = Instant::now();
        ended.notified().await;
        assert!(written.elapsed() <= Duration::from_millis(500));
        let again = tokio::time::timeout(Duration::from_secs(60), ended.notified()).await;
        assert!(again.is_err());
    }

    /// The swap keeps a version only while it writes its health, which it does only on the message bus.
    #[tokio::test(start_paused = true)]
    async fn health_is_written_only_on_the_message_bus() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, _) = fixture(dir.path(), InstallOutcome::Swapping);
        let health = agent_install::health_path(dir.path());
        let online = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let connected = Arc::clone(&online);
        let connected = move || connected.load(std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(run_with(facts, connected, || {}));
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(!health.exists());
        online.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(5)).await;
        let written: Health = serde_json::from_slice(&std::fs::read(health).unwrap()).unwrap();
        assert_eq!(written.runtime_version.as_deref(), Some("v2"));
    }

    #[test]
    fn the_agent_state_carries_its_install() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, record) = fixture(dir.path(), InstallOutcome::Installed);
        let state = facts.agent_state();
        assert_eq!(state.install, Some(record));
        assert_eq!(state.runtime_version.as_deref(), Some("v2"));
        assert_eq!(state.seal_key, "seal-pub");
    }
}

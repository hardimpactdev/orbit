//! Reports node state and events to the Hub: the heartbeat in the presence bucket, and read-only facts the Hub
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
use orbit_proto::{HEARTBEAT_INTERVAL_SECS, Heartbeat, InstallOutcome, InstallRecord};
use serde_json::Value;
use tokio::time::Instant;

use crate::{ai_forwarder::DirectReady, executor::Context};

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
use orbit_agent::{Uplink, bus::HubOrigin, lane::HubKey};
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
    direct: DirectReady,
    /// The Hub's public key this node pinned. An order may pin it while the agent runs, so every report reads it anew.
    hub_key: HubKey,
    /// The Hub's HTTP origin this node keeps, as an order may bring one too.
    hub_origin: HubOrigin,
}

impl Facts {
    pub fn read(
        node: &str,
        started_at: DateTime<Utc>,
        settings: &roles::Settings,
        seal_key: String,
        direct: DirectReady,
        hub_key: HubKey,
        hub_origin: HubOrigin,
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
            direct,
            hub_key,
            hub_origin,
        }
    }

    pub fn agent_state(&self) -> orbit_proto::state::AgentState {
        let install = install_record(&self.state);
        // Until the swap has settled, the services door can still be the previous version's, which reads other answers.
        let settled = install
            .as_ref()
            .is_none_or(|record| record.outcome != InstallOutcome::Swapping);
        orbit_proto::state::AgentState {
            version: crate::VERSION.into(),
            started_at: self.started_at,
            runtime_version: self.runtime_version.clone(),
            sha256: self.sha256.clone(),
            install,
            seal_key: self.seal_key.clone(),
            ai_router_direct_ready: settled && self.direct.get(),
            hub_public_key: self.hub_key.text(),
            hub_url: self.hub_origin.get(),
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
            ai_router_direct_ready: agent.ai_router_direct_ready,
            hub_public_key: agent.hub_public_key,
        }
    }
}

/// Whether no swap of the agent is under way: one that fails puts the agent of before back.
pub fn install_settled(state: &Path) -> bool {
    install_record(state).is_none_or(|record| record.outcome != InstallOutcome::Swapping)
}

fn install_record(state: &Path) -> Option<InstallRecord> {
    serde_json::from_slice(&std::fs::read(agent_install::record_path(state)).ok()?).ok()
}

/// Publishes periodic heartbeats over NATS and reports a startup swap as soon as it finishes, for as long as `uplink` goes there.
/// Writes the swap's health file only after the presence bucket stores the heartbeat. Once the agent is on the message bus a
/// heartbeat proves nothing, also one that was on its way: only the state reports count there.
pub async fn run(
    js: async_nats::jetstream::Context,
    subject: String,
    facts: Facts,
    uplink: Uplink,
) {
    let heartbeats = run_with(facts, |payload| async {
        orbit_proto::kv::put(&js, subject.clone(), payload).await?;
        if uplink.is_bus() {
            return Err("the agent left NATS meanwhile".into());
        }
        Ok(())
    });
    tokio::select! {
        () = heartbeats => {}
        () = uplink.left_nats() => {}
    }
}

async fn run_with<F: Future<Output = Result<(), String>>>(
    facts: Facts,
    put: impl Fn(Vec<u8>) -> F,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    // The swap runs in another process. Watch its atomic rename only while a startup
    // swap is pending, and bound the extra reads if the helper never finishes.
    let watch_until = Instant::now() + Duration::from_secs(15);
    let mut pending = None;
    loop {
        let early = tokio::select! {
            biased;
            _ = tick.tick() => false,
            _ = tokio::time::sleep(Duration::from_millis(250)),
                if pending.is_some() && Instant::now() < watch_until => true,
        };
        let hb = facts.heartbeat();
        if early
            && !hb.install.as_ref().is_some_and(|record| {
                Some(record.id) == pending && record.outcome != InstallOutcome::Swapping
            })
        {
            continue;
        }
        if let Some(record) = &hb.install {
            pending = (record.outcome == InstallOutcome::Swapping).then_some(record.id);
        }
        let payload = match serde_json::to_vec(&hb) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(%err, "encode heartbeat");
                continue;
            }
        };
        match put(payload).await {
            Ok(()) => {
                if early {
                    tick.reset();
                }
                facts.write_health(hb.sent_at);
            }
            Err(err) => tracing::warn!(%err, "heartbeat put failed"),
        }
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
            node: "n1".into(),
            started_at: Utc::now(),
            state: state.to_path_buf(),
            runtime_version: Some("v2".into()),
            sha256: Some("b".repeat(64)),
            seal_key: "seal-pub".into(),
            direct: DirectReady::new(std::sync::Arc::default()),
            hub_key: HubKey::default(),
            hub_origin: HubOrigin::default(),
        };
        (facts, record)
    }

    fn observe(facts: Facts) -> tokio::sync::mpsc::UnboundedReceiver<Heartbeat> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            run_with(facts, |payload| {
                tx.send(serde_json::from_slice::<Heartbeat>(&payload).unwrap())
                    .unwrap();
                std::future::ready(Ok(()))
            })
            .await;
        });
        rx
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_install_gets_one_prompt_heartbeat_then_normal_cadence() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, mut record) = fixture(dir.path(), InstallOutcome::Swapping);
        let mut rx = observe(facts);
        assert_eq!(rx.recv().await.unwrap().install.as_ref(), Some(&record));
        let start = Instant::now();
        // Keep the normal heartbeat while the swap verifies five seconds of health.
        assert_eq!(rx.recv().await.unwrap().install.as_ref(), Some(&record));
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        record.outcome = InstallOutcome::Installed;
        agent_install::write_json(&agent_install::record_path(dir.path()), &record).unwrap();
        let written = Instant::now();
        assert_eq!(rx.recv().await.unwrap().install.as_ref(), Some(&record));
        assert!(written.elapsed() <= Duration::from_millis(500));

        let sent = Instant::now();
        assert_eq!(rx.recv().await.unwrap().install, Some(record));
        assert_eq!(sent.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_swapping_record_stops_fast_checks_after_startup() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, mut record) = fixture(dir.path(), InstallOutcome::Swapping);
        let mut rx = observe(facts);
        let start = Instant::now();
        for seconds in [0, 5, 10, 15] {
            assert_eq!(rx.recv().await.unwrap().install.as_ref(), Some(&record));
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
        record.outcome = InstallOutcome::RolledBack;
        agent_install::write_json(&agent_install::record_path(dir.path()), &record).unwrap();
        assert_eq!(rx.recv().await.unwrap().install, Some(record));
        assert_eq!(start.elapsed(), Duration::from_secs(20));
    }

    #[test]
    fn agent_state_and_heartbeat_carry_the_same_facts() {
        let dir = tempfile::tempdir().unwrap();
        let (facts, record) = fixture(dir.path(), InstallOutcome::Installed);
        let state = facts.agent_state();
        let hb = facts.heartbeat();
        assert_eq!(state.version, hb.version);
        assert_eq!(state.started_at, hb.started_at);
        assert_eq!(state.runtime_version, hb.runtime_version);
        assert_eq!(state.sha256, hb.sha256);
        assert_eq!(state.install, hb.install);
        assert_eq!(state.install, Some(record));
        assert_eq!(state.seal_key, hb.seal_key);
        assert!(!state.ai_router_direct_ready && !hb.ai_router_direct_ready);
        assert_eq!((state.hub_public_key, hb.hub_public_key), (None, None));

        // A key an order pins while the agent runs is in the next report of both.
        let key = "A".repeat(43);
        facts.hub_key.pin(&key, |_| Ok(())).unwrap();
        assert_eq!(facts.agent_state().hub_public_key.as_ref(), Some(&key));
        assert_eq!(facts.heartbeat().hub_public_key, Some(key));

        // The origin is in the state report alone.
        assert_eq!(facts.agent_state().hub_url, None);
        let order = serde_json::json!({"hub_url": "https://Hub.example.com:8443/"});
        facts.hub_origin.keep_ordered(&order, |_| Ok(())).unwrap();
        let kept = facts.agent_state().hub_url;
        assert_eq!(kept.as_deref(), Some("https://hub.example.com:8443"));
    }

    #[test]
    fn direct_readiness_is_reported_live_and_not_during_a_swap() {
        let dir = tempfile::tempdir().unwrap();
        for (outcome, reported) in [
            (InstallOutcome::Installed, true),
            (InstallOutcome::Swapping, false),
            (InstallOutcome::RolledBack, true),
        ] {
            let (facts, _) = fixture(dir.path(), outcome);
            assert!(!facts.agent_state().ai_router_direct_ready);
            facts.direct.set(true);
            assert_eq!(facts.agent_state().ai_router_direct_ready, reported);
            assert_eq!(facts.heartbeat().ai_router_direct_ready, reported);
            facts.direct.set(false);
            assert!(!facts.agent_state().ai_router_direct_ready);
        }
    }
}

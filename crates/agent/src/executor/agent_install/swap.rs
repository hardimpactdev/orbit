//! The swap of the agent Tool's install or update. It runs outside the agent, in the transient unit
//! `<prefix>-agent-install.service`, from the previous version's binary, so restarting the agent
//! does not stop it and a new version that fails cannot stop the way back.
//!
//! Ported from the old agent's `commands/agent.rs` (`replace`, `Observer::restart_and_check`):
//! replace, restart the agent, require it to come up and stay active for the health window, restart
//! the services that run the same binary, and on any failure put the kept version back and restart
//! everything again. Here the kept binary is the previous version folder and the replacement is a
//! flip of `current`. Orbit's observer check (the running digest on an active unit) becomes: the
//! unit's main process runs the new version's binary and has published a heartbeat.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::{InstallOutcome, InstallRecord};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Health, containers, record_path, runtime, write_json};

/// How long a restarted agent has to publish its first heartbeat.
pub const HEALTH_WAIT: Duration = Duration::from_secs(30);
/// The agent must stay active this long after its first heartbeat (Orbit's `HEALTH_WINDOW`).
pub const HEALTH_WINDOW: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(500);
/// How long one `systemctl` or `incus` command may take.
const COMMAND_SECS: &str = "90";

/// What the swap needs; the agent Tool's write leaves it next to the agent's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: Uuid,
    /// The runtime folder, `/opt/<prefix>-runtime`.
    pub root: PathBuf,
    pub version: String,
    /// The version the agent ran when the install started; the way back.
    pub previous: String,
    /// The agent's unit on the host and in each container.
    pub unit: String,
    /// The Incus project of the Instance containers.
    pub project: String,
    /// The agent's state folder, which holds the heartbeat health file and the install record.
    pub state: PathBuf,
}

/// The node, as the swap sees it. Tests use a fake.
pub trait Host {
    /// Clears a start limit, then restarts the unit. Whether `systemctl restart` succeeded.
    fn restart(&mut self, unit: &str) -> bool;
    fn main_pid(&mut self, unit: &str) -> Option<u32>;
    fn active(&mut self, unit: &str) -> bool;
    /// The executable of a process.
    fn exe(&mut self, pid: u32) -> Option<PathBuf>;
    /// The agent's last heartbeat health file.
    fn health(&mut self) -> Option<Health>;
    /// The containers whose agent runs the host's binary.
    fn containers(&mut self) -> io::Result<Vec<String>>;
    /// Restarts the agent in a container when it runs there. Whether that worked.
    fn restart_container_agent(&mut self, container: &str) -> bool;
    fn now(&self) -> Instant;
    fn sleep(&mut self, duration: Duration);
}

/// Runs the swap and records how it ended.
pub fn run(plan: &Plan, host: &mut impl Host) -> InstallRecord {
    let record = |outcome, error: Option<String>| InstallRecord {
        id: plan.id,
        version: plan.version.clone(),
        previous: plan.previous.clone(),
        outcome,
        error,
        at: Utc::now(),
    };
    store(plan, &record(InstallOutcome::Swapping, None));
    let (outcome, error) = swap(plan, host);
    let done = record(outcome, error);
    store(plan, &done);
    done
}

pub(super) fn store(plan: &Plan, record: &InstallRecord) {
    if let Err(err) = write_json(&record_path(&plan.state), record) {
        tracing::error!(%err, "could not write the install record");
    }
}

fn swap(plan: &Plan, host: &mut impl Host) -> (InstallOutcome, Option<String>) {
    if let Err(err) = runtime::flip(&plan.root, &plan.version) {
        // The rename did not happen, so the previous version still runs.
        return (
            InstallOutcome::RolledBack,
            Some(format!("tool.agent_replace_failed: flip current: {err}")),
        );
    }
    tracing::info!(version = %plan.version, "current flipped; restarting the agent");
    let error = if !healthy(plan, host, &plan.version) {
        "tool.agent_health_check_failed: the new agent did not come up and stay active"
    } else if !restart_containers(plan, host) {
        "tool.agent_health_check_failed: a container agent did not restart"
    } else {
        return (InstallOutcome::Installed, None);
    };
    tracing::warn!(previous = %plan.previous, error, "flipping current back");
    if let Err(err) = runtime::flip(&plan.root, &plan.previous) {
        return (
            InstallOutcome::RollbackFailed,
            Some(format!(
                "{error}; tool.agent_rollback_failed: flip back: {err}"
            )),
        );
    }
    let back = healthy(plan, host, &plan.previous);
    let containers = restart_containers(plan, host);
    if back && containers {
        (InstallOutcome::RolledBack, Some(error.into()))
    } else {
        (
            InstallOutcome::RollbackFailed,
            Some(format!(
                "{error}; tool.agent_rollback_failed: the previous version did not come back"
            )),
        )
    }
}

/// Restarts the agent and waits until its main process runs `version`'s binary, has published a
/// heartbeat, and stays the same active process for the health window.
fn healthy(plan: &Plan, host: &mut impl Host, version: &str) -> bool {
    if !host.restart(&plan.unit) {
        return false;
    }
    let binary = runtime::agent(&plan.root, version);
    let deadline = host.now() + HEALTH_WAIT;
    let pid = loop {
        if let Some(pid) = host.main_pid(&plan.unit) {
            let beat = host
                .health()
                .is_some_and(|h| h.pid == pid && h.runtime_version.as_deref() == Some(version));
            if beat && host.exe(pid).as_deref() == Some(binary.as_path()) {
                break pid;
            }
        }
        if host.now() >= deadline {
            return false;
        }
        host.sleep(POLL);
    };
    let until = host.now() + HEALTH_WINDOW;
    while host.now() < until {
        host.sleep(POLL);
        if !host.active(&plan.unit) || host.main_pid(&plan.unit) != Some(pid) {
            return false;
        }
    }
    true
}

/// Restarts every container agent; all must succeed (Orbit's `restart_with`).
fn restart_containers(plan: &Plan, host: &mut impl Host) -> bool {
    let Ok(containers) = host.containers() else {
        return false;
    };
    let mut ok = true;
    for container in containers {
        let restarted = host.restart_container_agent(&container);
        tracing::info!(container, restarted, unit = %plan.unit, "container agent");
        ok = restarted && ok;
    }
    ok
}

/// The swap's process: reads the plan, runs the swap on this node and exits 0 when the new version
/// runs, 2 when the previous version runs again, 3 when neither came up.
pub fn main(plan: &Path) -> ExitCode {
    let plan: Plan = match std::fs::read(plan)
        .map_err(|e| e.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
    {
        Ok(plan) => plan,
        Err(err) => {
            tracing::error!(%err, "could not read the install plan");
            return ExitCode::from(1);
        }
    };
    let mut host = System {
        project: plan.project.clone(),
        unit: plan.unit.clone(),
        root: plan.root.clone(),
        state: plan.state.clone(),
    };
    let record = run(&plan, &mut host);
    tracing::info!(outcome = ?record.outcome, error = ?record.error, "agent install ended");
    ExitCode::from(match record.outcome {
        InstallOutcome::Installed => 0,
        InstallOutcome::RolledBack => 2,
        InstallOutcome::RollbackFailed | InstallOutcome::Swapping => 3,
    })
}

/// The real node: systemd, `/proc`, and Incus.
struct System {
    project: String,
    unit: String,
    root: PathBuf,
    state: PathBuf,
}

const INCUS_SOCKET: &str = "/var/lib/incus/unix.socket";

fn quiet(program: &str, args: &[&str]) -> bool {
    Command::new("timeout")
        .args(["--kill-after=10", COMMAND_SECS, program])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn output(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("timeout")
        .args(["--kill-after=10", COMMAND_SECS, program])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

impl Host for System {
    fn restart(&mut self, unit: &str) -> bool {
        // A start limit hit by earlier restarts must not fail a valid binary.
        quiet("systemctl", &["reset-failed", unit]);
        quiet("systemctl", &["restart", unit])
    }

    fn main_pid(&mut self, unit: &str) -> Option<u32> {
        output(
            "systemctl",
            &["show", "--property=MainPID", "--value", unit],
        )?
        .trim()
        .parse()
        .ok()
        .filter(|pid| *pid > 0)
    }

    fn active(&mut self, unit: &str) -> bool {
        quiet("systemctl", &["is-active", "--quiet", unit])
    }

    fn exe(&mut self, pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    fn health(&mut self) -> Option<Health> {
        serde_json::from_slice(&std::fs::read(super::health_path(&self.state)).ok()?).ok()
    }

    fn containers(&mut self) -> io::Result<Vec<String>> {
        if !Path::new(INCUS_SOCKET).exists() || !quiet("incus", &["project", "show", &self.project])
        {
            return Ok(Vec::new());
        }
        let listing = output(
            "incus",
            &["list", "--project", &self.project, "--format", "json"],
        )
        .ok_or_else(|| io::Error::other("incus list failed"))?;
        containers::mounting(&listing, &self.root.to_string_lossy())
    }

    fn restart_container_agent(&mut self, container: &str) -> bool {
        let exec = |args: &[&str]| {
            let mut argv = vec!["exec", "--project", &self.project, container, "--"];
            argv.extend_from_slice(args);
            quiet("incus", &argv)
        };
        if !exec(&["systemctl", "is-active", "--quiet", &self.unit]) {
            return true;
        }
        exec(&["systemctl", "restart", &self.unit])
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A node whose agent unit runs whatever binary `current` points at, as systemd would.
    struct Fake {
        plan: Plan,
        start: Instant,
        elapsed: Duration,
        /// Versions whose binary starts and keeps publishing heartbeats.
        good: Vec<String>,
        pid: u32,
        running: Option<String>,
        restarts: Vec<String>,
        containers: BTreeMap<String, bool>,
        container_restarts: Vec<String>,
        listing_fails: bool,
    }

    impl Fake {
        fn new(plan: &Plan, good: &[&str]) -> Self {
            Self {
                plan: plan.clone(),
                start: Instant::now(),
                elapsed: Duration::ZERO,
                good: good.iter().map(|g| (*g).to_owned()).collect(),
                pid: 100,
                running: Some(plan.previous.clone()),
                restarts: Vec::new(),
                containers: BTreeMap::new(),
                container_restarts: Vec::new(),
                listing_fails: false,
            }
        }

        fn current(&self) -> String {
            runtime::current(&self.plan.root).unwrap().unwrap()
        }
    }

    impl Host for Fake {
        fn restart(&mut self, unit: &str) -> bool {
            assert_eq!(unit, self.plan.unit);
            let current = self.current();
            self.restarts.push(current.clone());
            self.pid += 1;
            self.running = self.good.contains(&current).then_some(current);
            true
        }
        fn main_pid(&mut self, _unit: &str) -> Option<u32> {
            // A binary that exits at once is restarted by systemd again and again: a new pid each time.
            if self.running.is_none() {
                self.pid += 1;
            }
            Some(self.pid)
        }
        fn active(&mut self, _unit: &str) -> bool {
            self.running.is_some()
        }
        fn exe(&mut self, _pid: u32) -> Option<PathBuf> {
            Some(runtime::agent(&self.plan.root, &self.current()))
        }
        fn health(&mut self) -> Option<Health> {
            self.running.clone().map(|version| Health {
                pid: self.pid,
                runtime_version: Some(version),
                sent_at: Utc::now(),
            })
        }
        fn containers(&mut self) -> io::Result<Vec<String>> {
            if self.listing_fails {
                return Err(io::Error::other("incus list failed"));
            }
            Ok(self.containers.keys().cloned().collect())
        }
        fn restart_container_agent(&mut self, container: &str) -> bool {
            self.container_restarts
                .push(format!("{container}@{}", self.current()));
            self.containers[container]
        }
        fn now(&self) -> Instant {
            self.start + self.elapsed
        }
        fn sleep(&mut self, duration: Duration) {
            self.elapsed += duration;
        }
    }

    fn plan() -> Plan {
        let base = std::env::temp_dir().join(format!("orbit-swap-{}", Uuid::new_v4()));
        let root = base.join("runtime");
        let state = base.join("state");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        runtime::flip(&root, "v1").unwrap();
        Plan {
            id: Uuid::new_v4(),
            root,
            version: "v2".into(),
            previous: "v1".into(),
            unit: "orbit-agent.service".into(),
            project: "orbit-instances".into(),
            state,
        }
    }

    fn stored(plan: &Plan) -> InstallRecord {
        serde_json::from_slice(&std::fs::read(record_path(&plan.state)).unwrap()).unwrap()
    }

    fn clean(plan: &Plan) {
        let _ = std::fs::remove_dir_all(plan.root.parent().unwrap());
    }

    #[test]
    fn a_good_version_stays_current_and_restarts_the_container_agents() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.containers.insert("instance-1".into(), true);
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert_eq!(record.error, None);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v2"));
        assert_eq!(host.restarts, ["v2"]);
        assert_eq!(host.container_restarts, ["instance-1@v2"]);
        assert_eq!(stored(&plan), record);
        // The health window is waited out.
        assert!(host.elapsed >= HEALTH_WINDOW);
        clean(&plan);
    }

    #[test]
    fn a_version_that_exits_at_once_is_rolled_back() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1"]);
        host.containers.insert("instance-1".into(), true);
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert!(
            record
                .error
                .as_deref()
                .unwrap()
                .starts_with("tool.agent_health_check_failed: the new agent")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        assert_eq!(host.restarts, ["v2", "v1"]);
        // Containers were never moved to the bad version; after the flip back they restart on v1.
        assert_eq!(host.container_restarts, ["instance-1@v1"]);
        assert_eq!(host.running.as_deref(), Some("v1"));
        assert_eq!(stored(&plan).outcome, InstallOutcome::RolledBack);
        // It gave the new agent the whole wait.
        assert!(host.elapsed >= HEALTH_WAIT);
        clean(&plan);
    }

    #[test]
    fn a_container_agent_that_does_not_restart_rolls_back() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.containers.insert("instance-1".into(), true);
        host.containers.insert("instance-2".into(), false);
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::RollbackFailed);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        assert_eq!(host.restarts, ["v2", "v1"]);
        assert_eq!(
            host.container_restarts,
            [
                "instance-1@v2",
                "instance-2@v2",
                "instance-1@v1",
                "instance-2@v1"
            ]
        );
        clean(&plan);
    }

    #[test]
    fn a_container_listing_that_fails_rolls_back() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.listing_fails = true;
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::RollbackFailed);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        clean(&plan);
    }

    #[test]
    fn a_previous_version_that_fails_too_reports_rollback_failed() {
        let plan = plan();
        let mut host = Fake::new(&plan, &[]);
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::RollbackFailed);
        assert!(
            record
                .error
                .as_deref()
                .unwrap()
                .contains("tool.agent_rollback_failed")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        clean(&plan);
    }

    #[test]
    fn a_stale_heartbeat_of_the_old_process_does_not_count() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        // The health file names the right version but another process.
        struct Stale(Fake);
        impl Host for Stale {
            fn restart(&mut self, unit: &str) -> bool {
                self.0.restart(unit)
            }
            fn main_pid(&mut self, unit: &str) -> Option<u32> {
                self.0.main_pid(unit)
            }
            fn active(&mut self, unit: &str) -> bool {
                self.0.active(unit)
            }
            fn exe(&mut self, pid: u32) -> Option<PathBuf> {
                self.0.exe(pid)
            }
            fn health(&mut self) -> Option<Health> {
                self.0.health().map(|h| Health { pid: 1, ..h })
            }
            fn containers(&mut self) -> io::Result<Vec<String>> {
                self.0.containers()
            }
            fn restart_container_agent(&mut self, c: &str) -> bool {
                self.0.restart_container_agent(c)
            }
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn sleep(&mut self, d: Duration) {
                self.0.sleep(d)
            }
        }
        host.running = None;
        let mut stale = Stale(host);
        let record = run(&plan, &mut stale);
        assert_ne!(record.outcome, InstallOutcome::Installed);
        clean(&plan);
    }

    #[test]
    fn plans_refuse_unknown_fields() {
        let plan = plan();
        let mut value = serde_json::to_value(&plan).unwrap();
        assert_eq!(serde_json::from_value::<Plan>(value.clone()).unwrap(), plan);
        value["extra"] = 1.into();
        assert!(serde_json::from_value::<Plan>(value).is_err());
        clean(&plan);
    }
}

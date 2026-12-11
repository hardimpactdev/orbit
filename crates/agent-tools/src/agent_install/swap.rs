//! The swap of the agent Tool's install or update. It runs outside the agent, in the transient unit
//! `<prefix>-agent-install.service`, from the previous version's binary, so restarting the agent
//! does not stop it and a new version that fails cannot stop the way back.
//!
//! Ported from the old agent's `commands/agent.rs` (`replace`, `Observer::restart_and_check`):
//! replace, restart the agent, require it to come up and stay active for the health window, and on
//! any failure put the kept version back and restart it again. Here the kept binary is the previous version folder and the replacement is a
//! flip of `current`. Orbit's observer check (the running digest on an active unit) becomes: the
//! unit's main process runs the new version's binary and has published a heartbeat.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::{InstallOutcome, InstallRecord};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Health, record_path, runtime, write_json};

/// How long a restarted agent has to publish its first heartbeat.
pub const HEALTH_WAIT: Duration = Duration::from_secs(30);
/// The agent must stay active this long after its first heartbeat (Orbit's `HEALTH_WINDOW`).
pub const HEALTH_WINDOW: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(500);
/// How long one `systemctl` command may take.
const COMMAND_SECS: &str = "90";

/// What the swap needs; the agent Tool's write leaves it next to the agent's state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub id: Uuid,
    /// The agent folder, `/opt/<prefix>-agent`.
    pub root: PathBuf,
    pub version: String,
    /// The version the agent ran when the install started; the way back.
    pub previous: String,
    /// The agent's unit.
    pub unit: String,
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
    /// Executable paths of running processes on the host, used to keep versions still referenced
    /// by live sibling units (such as `<prefix>-proxy.service`). Returns `Err` when `/proc` cannot
    /// be read so callers fail closed instead of pruning blindly.
    fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
    fn now(&self) -> Instant;
    fn sleep(&mut self, duration: Duration);
}

/// Runs the swap and records how it ended.
pub fn run(plan: &Plan, host: &mut impl Host) -> InstallRecord {
    let record = |outcome, error: Option<orbit_proto::ActionError>| InstallRecord {
        id: plan.id,
        version: plan.version.clone(),
        previous: plan.previous.clone(),
        outcome,
        error_code: error.as_ref().map(|error| error.code().into()),
        error: error.map(|error| error.to_string()),
        at: Utc::now(),
    };
    store(plan, &record(InstallOutcome::Swapping, None));
    let (outcome, error) = swap(plan, host);
    let done = record(outcome, error);
    store(plan, &done);
    if done.outcome == InstallOutcome::Installed {
        prune_old_versions(plan, host);
    }
    done
}

/// Best-effort cleanup of older `<root>/<version>` folders after a confirmed install.
/// Keeps `current` (`plan.version`), `previous` (1 rollback target), and any version referenced
/// by a running executable on the host (e.g. `orbit-proxy.service`).
fn prune_old_versions(plan: &Plan, host: &mut impl Host) {
    let mut keep = BTreeSet::new();
    keep.insert(plan.version.clone());
    if runtime::valid_version(&plan.previous) {
        keep.insert(plan.previous.clone());
    }
    if let Ok(Some(current)) = runtime::current(&plan.root) {
        keep.insert(current);
    }
    let exes = match host.running_exes() {
        Ok(exes) => exes,
        Err(err) => {
            tracing::warn!(
                %err,
                root = %plan.root.display(),
                "skipping agent version prune: cannot read running processes"
            );
            return;
        }
    };
    for exe in exes {
        if let Some(version) = runtime::version_for_root(&plan.root, &exe) {
            keep.insert(version);
        }
    }
    match runtime::prune(&plan.root, &keep) {
        Ok(removed) if !removed.is_empty() => {
            tracing::info!(
                root = %plan.root.display(),
                ?removed,
                "pruned superseded agent versions"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                %err,
                root = %plan.root.display(),
                "could not prune superseded agent versions"
            );
        }
    }
}

/// Sibling egress proxy unit for `<prefix>-agent.service` (`<prefix>-proxy.service`).
fn proxy_unit_for(agent_unit: &str) -> Option<String> {
    agent_unit
        .strip_suffix("-agent.service")
        .map(|prefix| format!("{prefix}-proxy.service"))
}

/// Reads `/proc/<pid>/exe` links under `proc_root`, skipping vanished/inaccessible entries.
/// Returns `Err` if `proc_root` itself cannot be read so callers fail closed.
fn proc_exes(proc_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = std::fs::read_dir(proc_root)?;
    Ok(entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|entry| std::fs::read_link(entry.path().join("exe")).ok())
        .collect())
}

pub(super) fn store(plan: &Plan, record: &InstallRecord) {
    if let Err(err) = write_json(&record_path(&plan.state), record) {
        tracing::error!(%err, "could not write the install record");
    }
}

fn swap(plan: &Plan, host: &mut impl Host) -> (InstallOutcome, Option<orbit_proto::ActionError>) {
    if let Err(err) = runtime::flip(&plan.root, &plan.version) {
        // The rename did not happen, so the previous version still runs.
        return (
            InstallOutcome::RolledBack,
            Some(orbit_proto::ActionError::coded(
                "tool.agent_replace_failed",
                format_args!("flip current: {err}"),
            )),
        );
    }
    tracing::info!(version = %plan.version, "current flipped; restarting the agent");
    if healthy(plan, host, &plan.version) {
        return (InstallOutcome::Installed, None);
    }
    let error = "tool.agent_health_check_failed: the new agent did not come up and stay active";
    tracing::warn!(previous = %plan.previous, error, "flipping current back");
    if let Err(err) = runtime::flip(&plan.root, &plan.previous) {
        return (
            InstallOutcome::RollbackFailed,
            Some(
                orbit_proto::ActionError::from(format!(
                    "{error}; tool.agent_rollback_failed: flip back: {err}"
                ))
                .with_code("tool.agent_rollback_failed"),
            ),
        );
    }
    if healthy(plan, host, &plan.previous) {
        (
            InstallOutcome::RolledBack,
            Some(orbit_proto::ActionError::from(error).with_code("tool.agent_health_check_failed")),
        )
    } else {
        (
            InstallOutcome::RollbackFailed,
            Some(
                orbit_proto::ActionError::from(format!(
                    "{error}; tool.agent_rollback_failed: the previous version did not come back"
                ))
                .with_code("tool.agent_rollback_failed"),
            ),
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

/// The swap's process: reads the plan, runs the swap on this node and exits 0 when the new version
/// runs, 2 when the previous version runs again, 3 when neither came up.
pub fn main(plan_file: &Path) -> ExitCode {
    let plan: Plan = match std::fs::read(plan_file)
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
        state: plan.state.clone(),
        proxy_unit: proxy_unit_for(&plan.unit),
    };
    let record = run(&plan, &mut host);
    // The plan is spent: the record holds the outcome.
    super::remove_plan(plan_file);
    tracing::info!(outcome = ?record.outcome, error = ?record.error, "agent install ended");
    ExitCode::from(match record.outcome {
        InstallOutcome::Installed => 0,
        InstallOutcome::RolledBack => 2,
        InstallOutcome::RollbackFailed | InstallOutcome::Swapping => 3,
    })
}

/// The real node: systemd and `/proc`.
struct System {
    state: PathBuf,
    proxy_unit: Option<String>,
}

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

    fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
        let mut exes = proc_exes(Path::new("/proc"))?;
        if let Some(proxy_unit) = self.proxy_unit.clone()
            && let Some(pid) = self.main_pid(&proxy_unit)
            && let Some(exe) = self.exe(pid)
        {
            exes.push(exe);
        }
        Ok(exes)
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
        running_exes: Vec<PathBuf>,
        fail_running_exes: bool,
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
                running_exes: Vec::new(),
                fail_running_exes: false,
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
        fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
            if self.fail_running_exes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "unreadable /proc",
                ));
            }
            Ok(self.running_exes.clone())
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
        for version in ["v1", "v2"] {
            let binary = root.join("source");
            std::fs::write(&binary, version).unwrap();
            runtime::build(&root, version, &binary, &[]).unwrap();
        }
        runtime::flip(&root, "v1").unwrap();
        Plan {
            id: Uuid::new_v4(),
            root,
            version: "v2".into(),
            previous: "v1".into(),
            unit: "orbit-agent.service".into(),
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
    fn a_good_version_stays_current() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert_eq!(record.error, None);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v2"));
        assert_eq!(host.restarts, ["v2"]);
        assert_eq!(stored(&plan), record);
        // The health window is waited out.
        assert!(host.elapsed >= HEALTH_WINDOW);
        clean(&plan);
    }

    #[test]
    fn a_version_that_exits_at_once_is_rolled_back() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1"]);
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
        assert_eq!(host.running.as_deref(), Some("v1"));
        assert_eq!(stored(&plan).outcome, InstallOutcome::RolledBack);
        // It gave the new agent the whole wait.
        assert!(host.elapsed >= HEALTH_WAIT);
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

    fn seed_version(root: &Path, version: &str) {
        let binary = root.join(".source");
        std::fs::write(&binary, version).unwrap();
        runtime::build(root, version, &binary, &[]).unwrap();
    }

    #[test]
    fn installed_swap_prunes_older_versions_while_keeping_current_previous_and_running_exes() {
        let plan = plan();
        seed_version(&plan.root, "v0-old");
        seed_version(&plan.root, "v0-proxy");
        std::fs::write(plan.root.join("README"), "note").unwrap();
        std::fs::create_dir_all(plan.root.join(".v3.stage")).unwrap();
        std::fs::create_dir_all(plan.root.join("unrelated")).unwrap();

        let mut host = Fake::new(&plan, &["v1", "v2"]);
        // Simulate orbit-proxy.service still executing an older version's binary.
        host.running_exes
            .push(runtime::agent(&plan.root, "v0-proxy"));

        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert!(plan.root.join("v2").is_dir(), "current version kept");
        assert!(plan.root.join("v1").is_dir(), "previous version kept");
        assert!(
            plan.root.join("v0-proxy").is_dir(),
            "version running in sibling unit kept"
        );
        assert!(!plan.root.join("v0-old").exists(), "older version pruned");
        assert!(plan.root.join("README").is_file(), "non-version file kept");
        assert!(
            plan.root.join(".v3.stage").is_dir(),
            "staging dir ignored by prune"
        );
        assert!(
            plan.root.join("unrelated").is_dir(),
            "unrelated dir without bin/orbit-agent ignored"
        );
        clean(&plan);
    }

    #[test]
    fn non_installed_outcomes_do_not_prune_older_versions() {
        for good in [&["v1"][..], &[][..]] {
            let plan = plan();
            seed_version(&plan.root, "v0-old");
            let mut host = Fake::new(&plan, good);
            let record = run(&plan, &mut host);
            assert_ne!(record.outcome, InstallOutcome::Installed);
            assert!(
                plan.root.join("v0-old").is_dir(),
                "older version must remain when outcome is {:?}",
                record.outcome
            );
            clean(&plan);
        }
    }

    #[test]
    fn proxy_unit_and_proc_exes_helpers() {
        assert_eq!(
            proxy_unit_for("orbit-agent.service").as_deref(),
            Some("orbit-proxy.service")
        );
        assert_eq!(
            proxy_unit_for("orbit-omega-agent.service").as_deref(),
            Some("orbit-omega-proxy.service")
        );
        assert_eq!(proxy_unit_for("custom.service"), None);

        let dir = std::env::temp_dir().join(format!("orbit-proc-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("1234")).unwrap();
        std::fs::create_dir_all(dir.join("self")).unwrap();
        std::os::unix::fs::symlink("/opt/orbit-agent/v0/bin/orbit-agent", dir.join("1234/exe"))
            .unwrap();
        std::os::unix::fs::symlink("/opt/orbit-agent/v9/bin/orbit-agent", dir.join("self/exe"))
            .unwrap();
        assert_eq!(
            proc_exes(&dir).unwrap(),
            vec![PathBuf::from("/opt/orbit-agent/v0/bin/orbit-agent")]
        );
        assert!(proc_exes(&dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        // Fail closed: unreadable /proc skips pruning old agent versions.
        let plan = plan();
        seed_version(&plan.root, "v0-old");
        let mut host = Fake::new(&plan, &["v2"]);
        host.fail_running_exes = true;
        let record = run(&plan, &mut host);
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert!(plan.root.join("v0-old").is_dir());
        clean(&plan);
    }
}

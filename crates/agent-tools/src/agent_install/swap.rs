//! The swap of the agent Tool's install or update. It runs outside the agent, in its own job (the transient unit
//! `<prefix>-agent-install.service` on Linux, the one-shot LaunchDaemon `<unit>-install` on macOS), from the previous
//! version's binary, so restarting the agent does not stop it and a new version that fails cannot stop the way back.
//!
//! Ported from the old agent's `commands/agent.rs` (`replace`, `Observer::restart_and_check`):
//! replace, restart the agent, require it to come up and stay active for the health window, and on
//! any failure put the kept version back and restart it again. Here the kept binary is the previous version folder and the replacement is a
//! flip of `current`. Orbit's observer check (the running digest on an active unit) becomes: the
//! unit's main process runs the new version's binary and has published a heartbeat.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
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
/// How long a restarted managed proxy has to run the target binary and accept TCP connections.
pub const PROXY_HEALTH_WAIT: Duration = Duration::from_secs(15);
/// The managed proxy must stay active and listening this long after its first ready check.
pub const PROXY_HEALTH_WINDOW: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(500);
/// How long one `systemctl` or `launchctl` command may take.
pub const COMMAND_LIMIT: Duration = Duration::from_secs(90);

/// A previously running Orbit-managed sibling egress proxy service (`<prefix>-proxy.service`)
/// that executes `<root>/current/bin/orbit-agent proxy --listen <listen_addr> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedProxy {
    /// Systemd unit name (e.g. `orbit-proxy.service`).
    pub unit: String,
    /// Socket address from `--listen <addr:port>`, probed for TCP readiness after restart.
    pub listen_addr: SocketAddr,
    /// Version folder currently executed by the proxy before the swap, if still present under `<root>`.
    pub previous_version: Option<String>,
}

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
    /// How `version` is activated (`versioned` on Linux, `fixed_live` on macOS).
    #[serde(default)]
    pub target_mode: runtime::ActivationMode,
    /// How `previous` ran before this swap, so rollback restores the right layout.
    #[serde(default)]
    pub previous_mode: runtime::ActivationMode,
    /// Expected SHA-256 of `<root>/<version>/bin/orbit-agent`, checked on fixed-path activation
    /// and matched against the restarted agent's health file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_binary_sha256: Option<String>,
    /// Expected SHA-256 of `<root>/<previous>/bin/orbit-agent`, checked when rolling back `live`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_binary_sha256: Option<String>,
    /// Optional prior recovery version to retain across pruning (for example the original
    /// pre-migration version during a same-version fixed-path activation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_version: Option<String>,
}

/// The node, as the swap sees it. Tests use a fake.
pub trait Host {
    /// Restarts the agent's service (clearing a systemd start limit first). Whether the restart succeeded.
    fn restart(&mut self, unit: &str) -> bool;
    fn main_pid(&mut self, unit: &str) -> Option<u32>;
    fn active(&mut self, unit: &str) -> bool;
    /// The executable of a process.
    fn exe(&mut self, pid: u32) -> Option<PathBuf>;
    /// The agent's last heartbeat health file.
    fn health(&mut self) -> Option<Health>;
    /// Atomically publishes one install record.
    fn write_record(&mut self, path: &Path, record: &InstallRecord) -> std::io::Result<()> {
        write_json(path, record)
    }
    /// Executable paths of running processes on the host, used to keep versions still referenced
    /// by live sibling units (such as `<prefix>-proxy.service`). Returns `Err` when the process table cannot
    /// be read so callers fail closed instead of pruning blindly.
    fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
    /// Returns the previously running Orbit-managed sibling egress proxy for `root`, if one is
    /// active now. Returns `None` when no sibling proxy applies (including macOS), when the unit
    /// is missing/inactive/stopped, or when it is an unrelated service.
    fn managed_proxy(&mut self, _root: &Path) -> Option<ManagedProxy> {
        None
    }
    /// Replaces the proxy without stopping the current listeners.
    fn replace_proxy(&mut self, unit: &str) -> bool {
        self.restart(unit)
    }
    /// Release the previous process only after external readiness succeeds.
    fn commit_proxy(&mut self, _unit: &str) {}
    /// Restore the previous proxy independently of the unresponsive candidate.
    fn resume_proxy(&mut self, _unit: &str) -> Option<u32> {
        None
    }
    /// The local services endpoint must identify the serving process.
    fn services_ready(&mut self, addr: SocketAddr, pid: u32) -> bool {
        services_ready(addr, pid)
    }
    /// Whether `addr` accepts a TCP connection right now (proving the proxy listener is ready).
    fn tcp_ready(&mut self, _addr: SocketAddr) -> bool {
        false
    }
    /// Points `current` at `version` ([`runtime::flip`]).
    fn flip(&mut self, root: &Path, version: &str) -> std::io::Result<()> {
        runtime::flip(root, version)
    }
    /// Verifies a candidate bare binary before activating it into `<root>/live/bin/orbit-agent`.
    /// On macOS this enforces the strict Developer ID Application signature policy.
    fn verify_fixed_binary(&mut self, _binary: &Path) -> Result<(), crate::ToolError> {
        Ok(())
    }
    /// Verifies a candidate `Orbit Agent.app` bundle before activating it into
    /// `<root>/live/Orbit Agent.app`. On macOS this enforces deep strict Developer ID Application
    /// signing, `Info.plist`, and `Orbit.icns` policy.
    fn verify_fixed_app_bundle(&mut self, _app_dir: &Path) -> Result<(), crate::ToolError> {
        Ok(())
    }
    /// Prepares platform launch configuration after target activation and before restarting the
    /// agent (e.g., on macOS `Orbit Agent.app`, runs best-effort `lsregister` and reconciles the
    /// LaunchDaemon plist so `bootout` + `bootstrap` refreshes Login Items).
    fn prepare_launch_environment(
        &mut self,
        _root: &Path,
        _unit: &str,
    ) -> Result<(), crate::ToolError> {
        Ok(())
    }
    /// Retire the previous launch configuration only after the new agent is healthy.
    fn commit_launch_environment(&mut self) -> Result<(), crate::ToolError> {
        Ok(())
    }
    /// Reverts any launch configuration change made by [`Self::prepare_launch_environment`] when
    /// rolling back after a failed swap or health check.
    fn rollback_launch_environment(&mut self, _unit: &str) -> Result<(), crate::ToolError> {
        Ok(())
    }
    /// Activates `version` using `mode`: flips `current -> version` for `Versioned`, or atomically
    /// installs `<root>/<version>` (legacy bare binary or signed `Orbit Agent.app` bundle) into
    /// `<root>/live` and points `current -> live` for `FixedLive`.
    fn activate(
        &mut self,
        root: &Path,
        version: &str,
        mode: runtime::ActivationMode,
        expected_binary_sha256: Option<&str>,
    ) -> Result<(), crate::ToolError> {
        match mode {
            runtime::ActivationMode::Versioned => self
                .flip(root, version)
                .map_err(|err| crate::ToolError::new("tool.agent_replace_failed", err.to_string())),
            runtime::ActivationMode::FixedLive => {
                runtime::activate_live_checked(root, version, expected_binary_sha256, |target| {
                    match target {
                        runtime::VerifyTarget::BareBinary(bin) => self.verify_fixed_binary(bin),
                        runtime::VerifyTarget::AppBundle(app) => self.verify_fixed_app_bundle(app),
                    }
                })
                .map(|_| ())
            }
        }
    }
    fn now(&self) -> Instant;
    fn sleep(&mut self, duration: Duration);
}

/// Runs the swap, returning an error if its recovery marker or final receipt cannot be saved.
pub fn run(plan: &Plan, host: &mut impl Host) -> std::io::Result<InstallRecord> {
    let record = |outcome, error: Option<orbit_proto::ActionError>| InstallRecord {
        id: plan.id,
        version: plan.version.clone(),
        previous: plan.previous.clone(),
        outcome,
        error_code: error.as_ref().map(|error| error.code().into()),
        error: error.map(|error| error.to_string()),
        busy_reason: None,
        at: Utc::now(),
    };
    // Startup recovery needs this marker even if the terminal write fails.
    let path = record_path(&plan.state);
    let swapping = record(InstallOutcome::Swapping, None);
    retry_record_write(|| host.write_record(&path, &swapping))?;
    let (outcome, error) = swap(plan, host);
    if outcome == InstallOutcome::Installed {
        // Prune before storing `Installed` so the Gateway still holds the node lock and no
        // follow-up upgrade can stage a newer version while superseded folders are swept.
        prune_old_versions(plan, host);
    }
    let done = record(outcome, error);
    retry_record_write(|| host.write_record(&path, &done))?;
    Ok(done)
}

/// Best-effort cleanup of older `<root>/<version>` folders after a confirmed install.
/// Keeps `current` / active `live` version (`plan.version`), `previous` (rollback target), any
/// recorded `recovery_version`, and any version referenced by a running executable on the host
/// (e.g. `orbit-proxy.service`). Never prunes during a same-version fixed-path migration so the
/// original pre-migration recovery version remains intact on disk.
fn prune_old_versions(plan: &Plan, host: &mut impl Host) {
    runtime::sweep_live_stages(&plan.root);
    if plan.version == plan.previous {
        return;
    }
    let mut keep = BTreeSet::new();
    keep.insert(plan.version.clone());
    if runtime::valid_version(&plan.previous) {
        keep.insert(plan.previous.clone());
    }
    if let Some(recovery) = plan
        .recovery_version
        .as_deref()
        .filter(|v| runtime::valid_version(v))
    {
        keep.insert(recovery.to_owned());
    }
    match runtime::current(&plan.root) {
        Ok(Some(current)) if current == runtime::LIVE => {
            if let Some(active) = runtime::live_version(&plan.root) {
                keep.insert(active);
            } else {
                tracing::warn!(
                    root = %plan.root.display(),
                    "skipping agent version prune: cannot read active live version"
                );
                return;
            }
        }
        Ok(Some(current)) => {
            keep.insert(current);
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                %err,
                root = %plan.root.display(),
                "skipping agent version prune: cannot read current link"
            );
            return;
        }
    }
    if runtime::live_dir(&plan.root).exists()
        && let Some(active) = runtime::live_version(&plan.root)
    {
        keep.insert(active);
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
        if let Some(running) = runtime::inspect_running(&plan.root, &exe) {
            keep.insert(running.version().to_owned());
        } else if let Some(version) = runtime::version_for_root(&plan.root, &exe) {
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

/// Retry only the atomic write. The swap and its health checks must run just once.
pub(super) fn retry_record_write(
    mut write: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    for _ in 0..2 {
        match write() {
            Ok(()) => return Ok(()),
            Err(err) => tracing::warn!(%err, "retrying install record write"),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    write()
}

fn swap(plan: &Plan, host: &mut impl Host) -> (InstallOutcome, Option<orbit_proto::ActionError>) {
    // Snapshot the sibling proxy before flipping `current`: only a previously running managed
    // proxy is refreshed, and inactive, missing, or unrelated services are never started.
    let proxy = host.managed_proxy(&plan.root);

    if let Err(err) = host.activate(
        &plan.root,
        &plan.version,
        plan.target_mode,
        plan.target_binary_sha256.as_deref(),
    ) {
        // The agent was not restarted, so the previous version still runs. Activation may have
        // failed after renaming `current` or `live`, so restore the previous on-disk layout before
        // reporting a rollback.
        let code = err.code;
        let error = format!("{code}: activate {}: {}", plan.version, err.detail);
        return match restore_previous(plan, host) {
            Ok(()) => (
                InstallOutcome::RolledBack,
                Some(orbit_proto::ActionError::from(error).with_code(code)),
            ),
            Err(restore) => (
                InstallOutcome::RollbackFailed,
                Some(
                    orbit_proto::ActionError::from(format!(
                        "{error}; tool.agent_rollback_failed: previous {} could not be restored: {restore}",
                        plan.previous
                    ))
                    .with_code("tool.agent_rollback_failed"),
                ),
            ),
        };
    }
    if let Err(err) = host.prepare_launch_environment(&plan.root, &plan.unit) {
        let code = err.code;
        let error = format!(
            "{code}: prepare launch for {}: {}",
            plan.version, err.detail
        );
        let rollback_env = host.rollback_launch_environment(&plan.unit);
        let restore_disk = restore_previous(plan, host);
        return match (rollback_env, restore_disk) {
            (Ok(()), Ok(())) => (
                InstallOutcome::RolledBack,
                Some(orbit_proto::ActionError::from(error).with_code(code)),
            ),
            (env_res, disk_res) => {
                let mut detail = String::new();
                if let Err(env_err) = env_res {
                    detail.push_str(&format!("launch environment restore failed: {env_err}"));
                }
                if let Err(disk_err) = disk_res {
                    if !detail.is_empty() {
                        detail.push_str("; ");
                    }
                    detail.push_str(&format!(
                        "previous {} could not be restored: {disk_err}",
                        plan.previous
                    ));
                }
                (
                    InstallOutcome::RollbackFailed,
                    Some(
                        orbit_proto::ActionError::from(format!(
                            "{error}; tool.agent_rollback_failed: {detail}"
                        ))
                        .with_code("tool.agent_rollback_failed"),
                    ),
                )
            }
        };
    }
    tracing::info!(
        version = %plan.version,
        mode = ?plan.target_mode,
        "target version activated; restarting the agent"
    );
    if !healthy(
        plan,
        host,
        &plan.version,
        plan.target_mode,
        plan.target_binary_sha256.as_deref(),
    ) {
        let error = "tool.agent_health_check_failed: the new agent did not come up and stay active";
        tracing::warn!(
            previous = %plan.previous,
            previous_mode = ?plan.previous_mode,
            error,
            "restoring previous version"
        );
        return rollback(plan, host, error, None);
    }

    if let Some(proxy) = proxy {
        if proxy_already_ready(plan, host, &proxy, &plan.version) {
            tracing::info!(
                unit = %proxy.unit,
                version = %plan.version,
                "managed proxy already runs the target binary and listens; skipping restart"
            );
        } else {
            tracing::info!(
                unit = %proxy.unit,
                version = %plan.version,
                listen = %proxy.listen_addr,
                "replacing managed proxy onto the new binary"
            );
            if !host.replace_proxy(&proxy.unit)
                || !wait_proxy_healthy(plan, host, &proxy, &plan.version, None)
            {
                let error = format!(
                    "tool.agent_health_check_failed: managed proxy {} did not become ready on {}",
                    proxy.unit, plan.version
                );
                tracing::warn!(previous = %plan.previous, %error, "flipping current back");
                return rollback(plan, host, &error, Some(&proxy));
            }
            host.commit_proxy(&proxy.unit);
        }
    }

    if let Err(err) = host.commit_launch_environment() {
        return rollback(plan, host, &err.detail, None);
    }
    (InstallOutcome::Installed, None)
}

/// Restores `plan.previous` in `plan.previous_mode` and restarts the previous agent (and any
/// restarted managed proxy). Always tries to bring the previous agent back even when the proxy
/// rollback fails so the node can report `RollbackFailed` to the Gateway.
fn rollback(
    plan: &Plan,
    host: &mut impl Host,
    error: &str,
    proxy: Option<&ManagedProxy>,
) -> (InstallOutcome, Option<orbit_proto::ActionError>) {
    if let Err(err) = host.activate(
        &plan.root,
        &plan.previous,
        plan.previous_mode,
        plan.previous_binary_sha256.as_deref(),
    ) {
        let _ = host.rollback_launch_environment(&plan.unit);
        return (
            InstallOutcome::RollbackFailed,
            Some(
                orbit_proto::ActionError::from(format!(
                    "{error}; tool.agent_rollback_failed: restore {}: {err}",
                    plan.previous
                ))
                .with_code("tool.agent_rollback_failed"),
            ),
        );
    }
    if let Err(err) = host.rollback_launch_environment(&plan.unit) {
        return (
            InstallOutcome::RollbackFailed,
            Some(
                orbit_proto::ActionError::from(format!(
                    "{error}; tool.agent_rollback_failed: restore launch environment: {err}"
                ))
                .with_code("tool.agent_rollback_failed"),
            ),
        );
    }
    let proxy_ok = match proxy {
        Some(proxy) => {
            let previous = proxy.previous_version.as_deref().unwrap_or(&plan.previous);
            proxy_already_ready(plan, host, proxy, previous)
                || host
                    .resume_proxy(&proxy.unit)
                    .is_some_and(|pid| wait_proxy_healthy(plan, host, proxy, previous, Some(pid)))
        }
        None => true,
    };
    let agent_ok = healthy(
        plan,
        host,
        &plan.previous,
        plan.previous_mode,
        plan.previous_binary_sha256.as_deref(),
    );
    match (agent_ok, proxy_ok) {
        (true, true) => (
            InstallOutcome::RolledBack,
            Some(orbit_proto::ActionError::from(error).with_code("tool.agent_health_check_failed")),
        ),
        (false, true) => (
            InstallOutcome::RollbackFailed,
            Some(
                orbit_proto::ActionError::from(format!(
                    "{error}; tool.agent_rollback_failed: the previous version did not come back"
                ))
                .with_code("tool.agent_rollback_failed"),
            ),
        ),
        (true, false) => {
            let unit = proxy.map_or("proxy", |p| p.unit.as_str());
            (
                InstallOutcome::RollbackFailed,
                Some(
                    orbit_proto::ActionError::from(format!(
                        "{error}; tool.agent_rollback_failed: managed proxy {unit} did not come back on {}",
                        plan.previous
                    ))
                    .with_code("tool.agent_rollback_failed"),
                ),
            )
        }
        (false, false) => {
            let unit = proxy.map_or("proxy", |p| p.unit.as_str());
            (
                InstallOutcome::RollbackFailed,
                Some(
                    orbit_proto::ActionError::from(format!(
                        "{error}; tool.agent_rollback_failed: the previous version and managed proxy {unit} did not come back"
                    ))
                    .with_code("tool.agent_rollback_failed"),
                ),
            )
        }
    }
}

/// The bridge address of the services door paired with the internet listener.
pub fn services_addr(internet: SocketAddr) -> SocketAddr {
    SocketAddr::new(internet.ip(), 8319)
}

/// The old process can still accept from the shared queue during handover.
pub fn services_ready(addr: SocketAddr, pid: u32) -> bool {
    use std::io::{Read as _, Write as _};
    let probe = || -> std::io::Result<bool> {
        let limit = Some(Duration::from_millis(500));
        let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(500))?;
        stream.set_read_timeout(limit)?;
        stream.set_write_timeout(limit)?;
        stream.write_all(
            b"GET /_orbit/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )?;
        let mut response = String::new();
        stream.take(1024).read_to_string(&mut response)?;
        Ok(response.starts_with("HTTP/1.1 200 ")
            && response.ends_with(&format!("\r\n\r\norbit-proxy {pid}")))
    };
    probe().unwrap_or(false)
}

fn doors_ready(host: &mut impl Host, proxy: &ManagedProxy, pid: u32) -> bool {
    host.tcp_ready(proxy.listen_addr) && host.services_ready(services_addr(proxy.listen_addr), pid)
}

/// Whether `proxy` already executes `version`'s binary, is active, and accepts TCP connections.
fn proxy_already_ready(
    plan: &Plan,
    host: &mut impl Host,
    proxy: &ManagedProxy,
    version: &str,
) -> bool {
    if proxy.previous_version.as_deref() != Some(version) {
        return false;
    }
    let Some(pid) = host.main_pid(&proxy.unit) else {
        return false;
    };
    host.active(&proxy.unit)
        && host
            .exe(pid)
            .and_then(|exe| runtime::version_for_root(&plan.root, &exe))
            .as_deref()
            == Some(version)
        && doors_ready(host, proxy, pid)
}

/// Waits until the proxy main process executes `version`'s binary, accepts TCP
/// connections on its listen address, and stays the same active, listening process for
/// [`PROXY_HEALTH_WINDOW`].
fn wait_proxy_healthy(
    plan: &Plan,
    host: &mut impl Host,
    proxy: &ManagedProxy,
    version: &str,
    restored_pid: Option<u32>,
) -> bool {
    let deadline = host.now() + PROXY_HEALTH_WAIT;
    let pid = loop {
        if host.active(&proxy.unit)
            && let Some(pid) = host.main_pid(&proxy.unit)
            && restored_pid.is_none_or(|expected| pid == expected)
            && host
                .exe(pid)
                .and_then(|exe| runtime::version_for_root(&plan.root, &exe))
                .as_deref()
                == Some(version)
            && doors_ready(host, proxy, pid)
        {
            break pid;
        }
        if host.now() >= deadline {
            return false;
        }
        host.sleep(POLL);
    };
    let until = host.now() + PROXY_HEALTH_WINDOW;
    while host.now() < until {
        host.sleep(POLL);
        if !host.active(&proxy.unit)
            || host.main_pid(&proxy.unit) != Some(pid)
            || host
                .exe(pid)
                .and_then(|exe| runtime::version_for_root(&plan.root, &exe))
                .as_deref()
                != Some(version)
            || !doors_ready(host, proxy, pid)
        {
            return false;
        }
    }
    true
}

/// Ensures the on-disk layout matches `plan.previous` in `plan.previous_mode` when it does not
/// already (for example after an activation failure mid-way).
fn restore_previous(plan: &Plan, host: &mut impl Host) -> Result<(), String> {
    match plan.previous_mode {
        runtime::ActivationMode::Versioned => {
            if runtime::current(&plan.root)
                .map_err(|e| e.to_string())?
                .as_deref()
                == Some(plan.previous.as_str())
            {
                return Ok(());
            }
            tracing::warn!(
                previous = %plan.previous,
                "current moved before activation failed; pointing it back"
            );
            let restored = host.activate(
                &plan.root,
                &plan.previous,
                runtime::ActivationMode::Versioned,
                None,
            );
            match runtime::current(&plan.root).map_err(|e| e.to_string())? {
                Some(current) if current == plan.previous => Ok(()),
                current => Err(restored.err().map_or_else(
                    || format!("current points at {current:?}"),
                    |e| e.to_string(),
                )),
            }
        }
        runtime::ActivationMode::FixedLive => {
            let live_matches = runtime::current(&plan.root)
                .map_err(|e| e.to_string())?
                .as_deref()
                == Some(runtime::LIVE)
                && runtime::live_version(&plan.root).as_deref() == Some(plan.previous.as_str())
                && plan.previous_binary_sha256.as_deref().is_none_or(|sha| {
                    runtime::sha256_file(&runtime::live_executable(&plan.root))
                        .ok()
                        .as_deref()
                        == Some(sha)
                });
            if live_matches {
                return Ok(());
            }
            tracing::warn!(
                previous = %plan.previous,
                "live state moved before activation failed; restoring previous fixed-path binary"
            );
            host.activate(
                &plan.root,
                &plan.previous,
                runtime::ActivationMode::FixedLive,
                plan.previous_binary_sha256.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            if runtime::current(&plan.root)
                .map_err(|e| e.to_string())?
                .as_deref()
                == Some(runtime::LIVE)
                && runtime::live_version(&plan.root).as_deref() == Some(plan.previous.as_str())
            {
                Ok(())
            } else {
                Err(format!(
                    "live does not match previous version {}",
                    plan.previous
                ))
            }
        }
    }
}

fn exe_matches(
    plan: &Plan,
    host: &mut impl Host,
    pid: u32,
    version: &str,
    mode: runtime::ActivationMode,
    expected_binary_sha256: Option<&str>,
) -> bool {
    let Some(exe) = host.exe(pid) else {
        return false;
    };
    match mode {
        runtime::ActivationMode::Versioned => {
            runtime::version_for_root(&plan.root, &exe).as_deref() == Some(version)
        }
        runtime::ActivationMode::FixedLive => {
            runtime::is_live_exe_path(&plan.root, &exe)
                && runtime::current(&plan.root).ok().flatten().as_deref() == Some(runtime::LIVE)
                && runtime::live_version(&plan.root).as_deref() == Some(version)
                && expected_binary_sha256.is_none_or(|sha| {
                    runtime::sha256_file(&runtime::live_executable(&plan.root))
                        .ok()
                        .as_deref()
                        == Some(sha)
                })
        }
    }
}

fn running_matches(
    plan: &Plan,
    host: &mut impl Host,
    pid: u32,
    version: &str,
    mode: runtime::ActivationMode,
    expected_binary_sha256: Option<&str>,
) -> bool {
    if !exe_matches(plan, host, pid, version, mode, expected_binary_sha256) {
        return false;
    }
    let Some(h) = host.health() else {
        return false;
    };
    if h.pid != pid || h.runtime_version.as_deref() != Some(version) {
        return false;
    }
    match mode {
        runtime::ActivationMode::FixedLive => {
            let digest_ok = expected_binary_sha256
                .map_or(h.sha256.is_some(), |sha| h.sha256.as_deref() == Some(sha));
            let exe_ok = h
                .exe
                .as_deref()
                .is_some_and(|reported| runtime::is_live_exe_path(&plan.root, reported));
            digest_ok && exe_ok
        }
        runtime::ActivationMode::Versioned => match (expected_binary_sha256, h.sha256.as_deref()) {
            (Some(expected), Some(actual)) => actual == expected,
            _ => true,
        },
    }
}

/// Restarts the agent and waits until its main process runs `version`'s binary in `mode` (with a
/// fresh PID), has published a matching heartbeat, and stays the same active process for the
/// health window.
fn healthy(
    plan: &Plan,
    host: &mut impl Host,
    version: &str,
    mode: runtime::ActivationMode,
    expected_binary_sha256: Option<&str>,
) -> bool {
    let before_pid = host.main_pid(&plan.unit);
    if !host.restart(&plan.unit) {
        return false;
    }
    let deadline = host.now() + HEALTH_WAIT;
    let pid = loop {
        if let Some(pid) = host.main_pid(&plan.unit)
            && Some(pid) != before_pid
            && host.active(&plan.unit)
            && running_matches(plan, host, pid, version, mode, expected_binary_sha256)
        {
            break pid;
        }
        if host.now() >= deadline {
            return false;
        }
        host.sleep(POLL);
    };
    let until = host.now() + HEALTH_WINDOW;
    while host.now() < until {
        host.sleep(POLL);
        if !host.active(&plan.unit)
            || host.main_pid(&plan.unit) != Some(pid)
            || !exe_matches(plan, host, pid, version, mode, expected_binary_sha256)
        {
            return false;
        }
    }
    true
}

/// The swap's process: reads the plan, runs the swap on this node with the platform's [`Host`] and exits 0 when the
/// new version runs, 1 on a plan or record error, 2 when the previous version runs again, 3 when neither came up.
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
    let mut host = super::platform::swap_host(&plan);
    let exit = run_plan(plan_file, &plan, &mut host);
    super::platform::swap_ended(&plan);
    exit
}

fn run_plan(plan_file: &Path, plan: &Plan, host: &mut impl Host) -> ExitCode {
    let record = match run(plan, host) {
        Ok(record) => record,
        Err(err) => {
            tracing::error!(%err, id = %plan.id, "could not save install record, retaining plan");
            return ExitCode::FAILURE;
        }
    };
    super::remove_plan(plan_file);
    tracing::info!(outcome = ?record.outcome, error = ?record.error, "agent install ended");
    ExitCode::from(match record.outcome {
        InstallOutcome::Installed => 0,
        InstallOutcome::RolledBack => 2,
        InstallOutcome::RollbackFailed | InstallOutcome::Swapping => 3,
    })
}

/// Runs a service manager command within [`COMMAND_LIMIT`]; whether it succeeded.
pub(super) fn quiet(program: &str, args: &[&str]) -> bool {
    let mut command = orbit_command::BoundedCommand::new(program, COMMAND_LIMIT);
    command.args(args).discard_stdout().discard_stderr();
    command.run().is_ok_and(|out| out.success())
}

/// Runs a service manager command within [`COMMAND_LIMIT`]; its standard output when it succeeded.
pub(super) fn output(program: &str, args: &[&str]) -> Option<String> {
    let mut command = orbit_command::BoundedCommand::new(program, COMMAND_LIMIT);
    command
        .args(args)
        .discard_stderr()
        .stdout_limit(64 * 1024)
        .on_overflow(orbit_command::Overflow::Kill);
    let out = command.run().ok()?;
    out.success().then(|| out.stdout_lossy())
}

/// The agent's last heartbeat health file in `state`.
pub(super) fn read_health(state: &Path) -> Option<Health> {
    serde_json::from_slice(&std::fs::read(super::health_path(state)).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_install::plan_path;

    /// A node whose agent (and optional sibling proxy) runs whatever binary `current` points at, as systemd would.
    struct Fake {
        plan: Plan,
        start: Instant,
        elapsed: Duration,
        terminal_failures_left: usize,
        /// Versions whose agent binary starts and keeps publishing heartbeats.
        good: Vec<String>,
        pid: u32,
        running: Option<String>,
        restarts: Vec<String>,
        running_exes: Vec<PathBuf>,
        fail_running_exes: bool,
        /// Record outcome observed on disk when `running_exes()` is called during pruning.
        record_outcome_during_prune: Option<InstallOutcome>,
        /// Flips to these versions rename `current` and then fail, as a failed folder sync would.
        flip_fails_after_rename: Vec<String>,
        /// Flips to these versions fail before the rename.
        flip_fails: Vec<String>,
        /// Optional managed sibling proxy (`orbit-proxy.service`) tracked by the fake node.
        proxy_unit: Option<String>,
        proxy_listen: SocketAddr,
        proxy_pid: u32,
        previous_proxy: Option<(u32, String)>,
        proxy_running: Option<String>,
        proxy_active: bool,
        /// Versions whose proxy binary runs and binds its TCP listener.
        proxy_good: Vec<String>,
        /// Versions whose proxy unit becomes active on the new exe, but never opens its listener.
        proxy_no_listener: Vec<String>,
        /// If true, restarting the proxy leaves it executing its old binary (stale proxy).
        proxy_stays_stale: bool,
        /// If set, proxy crashes/drops readiness after this many `tcp_ready` checks on the target version.
        proxy_drop_after_ready_checks: Option<usize>,
        proxy_ready_checks: usize,
        proxy_restarts: Vec<String>,
        services_failures: usize,
        services_checks: usize,
    }

    impl Fake {
        fn new(plan: &Plan, good: &[&str]) -> Self {
            let good_vec: Vec<String> = good.iter().map(|g| (*g).to_owned()).collect();
            Self {
                plan: plan.clone(),
                start: Instant::now(),
                elapsed: Duration::ZERO,
                terminal_failures_left: 0,
                good: good_vec.clone(),
                pid: 100,
                running: Some(plan.previous.clone()),
                restarts: Vec::new(),
                running_exes: Vec::new(),
                fail_running_exes: false,
                record_outcome_during_prune: None,
                flip_fails_after_rename: Vec::new(),
                flip_fails: Vec::new(),
                proxy_unit: None,
                proxy_listen: "10.253.2.1:3128".parse().unwrap(),
                proxy_pid: 200,
                previous_proxy: None,
                proxy_running: None,
                proxy_active: false,
                proxy_good: good_vec,
                proxy_no_listener: Vec::new(),
                proxy_stays_stale: false,
                proxy_drop_after_ready_checks: None,
                proxy_ready_checks: 0,
                proxy_restarts: Vec::new(),
                services_failures: 0,
                services_checks: 0,
            }
        }

        fn with_running_proxy(mut self, version: &str) -> Self {
            self.proxy_unit = Some("orbit-proxy.service".into());
            self.proxy_running = Some(version.into());
            self.proxy_active = true;
            self
        }

        fn current(&self) -> String {
            runtime::current(&self.plan.root).unwrap().unwrap()
        }

        fn is_proxy(&self, unit: &str) -> bool {
            self.proxy_unit.as_deref() == Some(unit)
        }
    }

    impl Host for Fake {
        fn resume_proxy(&mut self, unit: &str) -> Option<u32> {
            assert!(self.is_proxy(unit));
            let (pid, version) = self.previous_proxy.take()?;
            self.proxy_pid = pid;
            self.proxy_active = self.proxy_good.contains(&version);
            self.proxy_running = Some(version);
            Some(pid)
        }

        fn restart(&mut self, unit: &str) -> bool {
            let current = self.current();
            if self.is_proxy(unit) {
                assert!(
                    self.previous_proxy.is_none(),
                    "rollback must not reload a stalled proxy"
                );
                self.previous_proxy = self
                    .proxy_running
                    .clone()
                    .map(|version| (self.proxy_pid, version));
                self.proxy_restarts.push(current.clone());
                self.proxy_pid += 1;
                self.proxy_ready_checks = 0;
                if self.proxy_stays_stale {
                    self.proxy_active = self.proxy_running.is_some();
                    return true;
                }
                if self.proxy_good.contains(&current) || self.proxy_no_listener.contains(&current) {
                    self.proxy_running = Some(current);
                    self.proxy_active = true;
                } else {
                    self.proxy_running = None;
                    self.proxy_active = false;
                }
                return true;
            }
            assert_eq!(unit, self.plan.unit);
            self.restarts.push(current.clone());
            self.pid += 1;
            self.running = self.good.contains(&current).then_some(current);
            true
        }
        fn main_pid(&mut self, unit: &str) -> Option<u32> {
            if self.is_proxy(unit) {
                if !self.proxy_active {
                    return None;
                }
                return Some(self.proxy_pid);
            }
            // A binary that exits at once is restarted by systemd again and again: a new pid each time.
            if self.running.is_none() {
                self.pid += 1;
            }
            Some(self.pid)
        }
        fn active(&mut self, unit: &str) -> bool {
            if self.is_proxy(unit) {
                return self.proxy_active;
            }
            self.running.is_some()
        }
        fn exe(&mut self, pid: u32) -> Option<PathBuf> {
            if self.proxy_unit.is_some() && pid == self.proxy_pid {
                return self
                    .proxy_running
                    .as_deref()
                    .map(|ver| runtime::agent(&self.plan.root, ver));
            }
            Some(runtime::agent(&self.plan.root, &self.current()))
        }
        fn health(&mut self) -> Option<Health> {
            self.running.clone().map(|version| Health {
                pid: self.pid,
                runtime_version: Some(version),
                sent_at: Utc::now(),
                sha256: None,
                exe: None,
            })
        }
        fn write_record(&mut self, path: &Path, record: &InstallRecord) -> std::io::Result<()> {
            if record.outcome != InstallOutcome::Swapping && self.terminal_failures_left > 0 {
                self.terminal_failures_left -= 1;
                return Err(std::io::Error::other("receipt write failed"));
            }
            write_json(path, record)
        }
        fn running_exes(&mut self) -> std::io::Result<Vec<PathBuf>> {
            self.record_outcome_during_prune = std::fs::read(record_path(&self.plan.state))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<InstallRecord>(&bytes).ok())
                .map(|r| r.outcome);
            if self.fail_running_exes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "unreadable /proc",
                ));
            }
            let mut exes = self.running_exes.clone();
            if self.proxy_active
                && let Some(ver) = &self.proxy_running
            {
                exes.push(runtime::agent(&self.plan.root, ver));
            }
            Ok(exes)
        }
        fn managed_proxy(&mut self, _root: &Path) -> Option<ManagedProxy> {
            let unit = self.proxy_unit.clone()?;
            if !self.proxy_active {
                return None;
            }
            Some(ManagedProxy {
                unit,
                listen_addr: self.proxy_listen,
                previous_version: self.proxy_running.clone(),
            })
        }
        fn services_ready(&mut self, addr: SocketAddr, pid: u32) -> bool {
            assert_eq!(addr, "10.253.2.1:8319".parse().unwrap());
            assert_eq!(pid, self.proxy_pid);
            self.services_checks += 1;
            self.proxy_running.as_ref() != Some(&self.plan.version)
                || self.services_checks > self.services_failures
        }
        fn tcp_ready(&mut self, addr: SocketAddr) -> bool {
            assert_eq!(addr, self.proxy_listen);
            let Some(running) = self.proxy_running.as_deref() else {
                return false;
            };
            if !self.proxy_active || self.proxy_no_listener.iter().any(|v| v == running) {
                return false;
            }
            if running == self.plan.version
                && let Some(limit) = self.proxy_drop_after_ready_checks
            {
                self.proxy_ready_checks += 1;
                if self.proxy_ready_checks > limit {
                    self.proxy_active = false;
                    return false;
                }
            }
            true
        }
        fn flip(&mut self, root: &Path, version: &str) -> std::io::Result<()> {
            if self.flip_fails.iter().any(|v| v == version) {
                return Err(std::io::Error::other("flip refused"));
            }
            runtime::flip(root, version)?;
            if self.flip_fails_after_rename.iter().any(|v| v == version) {
                return Err(std::io::Error::other("fsync failed"));
            }
            Ok(())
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
            target_mode: runtime::ActivationMode::Versioned,
            previous_mode: runtime::ActivationMode::Versioned,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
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
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert_eq!(record.error, None);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v2"));
        assert_eq!(host.restarts, ["v2"]);
        assert_eq!(stored(&plan), record);
        // The health window is waited out.
        assert_eq!(host.elapsed, Duration::from_secs(5));
        clean(&plan);
    }

    #[test]
    fn activation_requires_a_persisted_swapping_record() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        std::fs::create_dir(record_path(&plan.state)).unwrap();
        assert!(run(&plan, &mut host).is_err());
        assert_eq!(host.current(), "v1");
        assert!(host.restarts.is_empty());
        clean(&plan);
    }

    #[test]
    fn terminal_write_retries_without_repeating_the_swap() {
        let plan = plan();
        let file = plan_path(&plan.state, plan.id);
        write_json(&file, &plan).unwrap();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.terminal_failures_left = 2;

        assert_eq!(run_plan(&file, &plan, &mut host), ExitCode::SUCCESS);
        assert_eq!(host.restarts, ["v2"]);
        assert_eq!(stored(&plan).outcome, InstallOutcome::Installed);
        assert!(!file.exists());
        clean(&plan);
    }

    #[test]
    fn exhausted_terminal_writes_leave_the_plan_and_swapping_record_for_startup() {
        let plan = plan();
        let file = plan_path(&plan.state, plan.id);
        write_json(&file, &plan).unwrap();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.terminal_failures_left = 4;

        assert_eq!(run_plan(&file, &plan, &mut host), ExitCode::FAILURE);
        assert_eq!(host.terminal_failures_left, 1);
        let record = stored(&plan);
        assert_eq!(record.outcome, InstallOutcome::Swapping);
        assert_eq!(record.id, plan.id);
        assert_eq!(
            serde_json::from_slice::<Plan>(&std::fs::read(file).unwrap()).unwrap(),
            plan
        );
        clean(&plan);
    }

    #[test]
    fn a_version_that_exits_at_once_is_rolled_back() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1"]);
        let record = run(&plan, &mut host).unwrap();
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
        let record = run(&plan, &mut host).unwrap();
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
        let record = run(&plan, &mut stale).unwrap();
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

        let record = run(&plan, &mut host).unwrap();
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
            let record = run(&plan, &mut host).unwrap();
            assert_ne!(record.outcome, InstallOutcome::Installed);
            assert!(
                plan.root.join("v0-old").is_dir(),
                "older version must remain when outcome is {:?}",
                record.outcome
            );
            clean(&plan);
        }
    }

    /// Fail closed: an unreadable process table skips pruning old agent versions.
    #[test]
    fn an_unreadable_process_table_skips_pruning() {
        let plan = plan();
        seed_version(&plan.root, "v0-old");
        let mut host = Fake::new(&plan, &["v2"]);
        host.fail_running_exes = true;
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert!(plan.root.join("v0-old").is_dir());
        clean(&plan);
    }

    /// The new agent may be reported through `current`: it still counts as the new version.
    #[test]
    fn an_agent_reported_through_current_counts_as_its_version() {
        let plan = plan();
        struct ViaCurrent(Fake);
        impl Host for ViaCurrent {
            fn restart(&mut self, unit: &str) -> bool {
                self.0.restart(unit)
            }
            fn main_pid(&mut self, unit: &str) -> Option<u32> {
                self.0.main_pid(unit)
            }
            fn active(&mut self, unit: &str) -> bool {
                self.0.active(unit)
            }
            fn exe(&mut self, _pid: u32) -> Option<PathBuf> {
                Some(self.0.plan.root.join("current").join(runtime::AGENT))
            }
            fn health(&mut self) -> Option<Health> {
                self.0.health()
            }
            fn now(&self) -> Instant {
                self.0.now()
            }
            fn sleep(&mut self, d: Duration) {
                self.0.sleep(d)
            }
        }
        let mut host = ViaCurrent(Fake::new(&plan, &["v1", "v2"]));
        assert_eq!(
            run(&plan, &mut host).unwrap().outcome,
            InstallOutcome::Installed
        );
        clean(&plan);
    }

    /// A flip that renamed `current` and then failed leaves `current` on `previous` before it reports a rollback; the
    /// agent is never restarted onto the unverified version.
    #[test]
    fn a_flip_that_fails_after_its_rename_restores_previous() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.flip_fails_after_rename.push("v2".into());
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_replace_failed")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        assert!(host.restarts.is_empty());
        clean(&plan);
    }

    /// When `current` cannot be pointed back at `previous`, the swap reports a failed rollback.
    #[test]
    fn a_flip_that_fails_after_its_rename_and_cannot_restore_reports_rollback_failed() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.flip_fails_after_rename.push("v2".into());
        host.flip_fails.push("v1".into());
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RollbackFailed);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_rollback_failed")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v2"));
        clean(&plan);
    }

    #[test]
    fn proxy_merge_swap_waits_for_both_ports() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v1");
        host.services_failures = 3;
        assert_eq!(
            run(&plan, &mut host).unwrap().outcome,
            InstallOutcome::Installed
        );
        assert!(host.elapsed >= HEALTH_WINDOW + POLL * 3 + PROXY_HEALTH_WINDOW);
        assert_eq!(host.proxy_restarts, ["v2"]);
        clean(&plan);
    }

    #[test]
    fn proxy_merge_swap_rolls_back_when_not_ready() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v1");
        host.services_failures = usize::MAX;
        assert_eq!(
            run(&plan, &mut host).unwrap().outcome,
            InstallOutcome::RolledBack
        );
        assert_eq!(host.proxy_restarts, ["v2"]);
        assert_eq!(host.proxy_pid, 200);
        assert_eq!(host.current(), "v1");
        assert!(host.elapsed >= PROXY_HEALTH_WAIT);
        clean(&plan);
    }

    #[test]
    fn proxy_merge_swap_resumes_the_prior_proxy_even_when_it_predates_the_agent() {
        let plan = plan();
        seed_version(&plan.root, "v0-proxy");
        let mut host = Fake::new(&plan, &["v0-proxy", "v1", "v2"]).with_running_proxy("v0-proxy");
        host.services_failures = usize::MAX;
        let old_pid = host.proxy_pid;
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(host.current(), "v1");
        assert_eq!(host.proxy_restarts, ["v2"]);
        assert_eq!(host.proxy_pid, old_pid);
        assert_eq!(host.proxy_running.as_deref(), Some("v0-proxy"));
        assert!(host.elapsed >= PROXY_HEALTH_WAIT + PROXY_HEALTH_WINDOW);
        clean(&plan);
    }

    #[test]
    fn running_managed_proxy_follows_the_upgraded_binary() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v1");
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert_eq!(record.error, None);
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v2"));
        assert_eq!(host.restarts, ["v2"]);
        assert_eq!(
            host.proxy_running.as_deref(),
            Some("v2"),
            "already-running orbit-proxy.service stayed drifted on {:?}",
            host.proxy_running
        );
        assert_eq!(host.proxy_restarts, ["v2"]);
        assert!(host.elapsed >= HEALTH_WINDOW + PROXY_HEALTH_WINDOW);
        // Prune ran while the install record was still `Swapping`, avoiding any cleanup race.
        assert_eq!(
            host.record_outcome_during_prune,
            Some(InstallOutcome::Swapping)
        );
        assert_eq!(stored(&plan).outcome, InstallOutcome::Installed);
        clean(&plan);
    }

    #[test]
    fn drifted_proxy_moves_to_new_version_and_old_version_prunes_once_unused() {
        let plan = plan();
        seed_version(&plan.root, "v0-proxy");
        seed_version(&plan.root, "v0-other");
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v0-proxy");
        host.running_exes
            .push(runtime::agent(&plan.root, "v0-other"));
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert_eq!(host.proxy_running.as_deref(), Some("v2"));
        assert_eq!(host.proxy_restarts, ["v2"]);
        assert!(
            !plan.root.join("v0-proxy").exists(),
            "replaced proxy version pruned"
        );
        assert!(
            plan.root.join("v0-other").is_dir(),
            "other running executable kept"
        );
        assert!(
            plan.root.join("v1").is_dir(),
            "previous rollback target kept"
        );
        assert!(plan.root.join("v2").is_dir(), "current version kept");
        clean(&plan);
    }

    #[test]
    fn stopped_or_missing_proxy_is_never_started() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]);
        host.proxy_unit = Some("orbit-proxy.service".into());
        host.proxy_active = false;
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert!(host.proxy_restarts.is_empty());
        assert!(!host.proxy_active);
        clean(&plan);
    }

    #[test]
    fn proxy_already_running_target_version_and_ready_skips_restart() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v2");
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::Installed);
        assert!(
            host.proxy_restarts.is_empty(),
            "already-current ready proxy should not restart"
        );
        assert_eq!(host.proxy_running.as_deref(), Some("v2"));
        clean(&plan);
    }

    #[test]
    fn agent_failure_rolls_back_without_restarting_live_proxy() {
        let plan = plan();
        seed_version(&plan.root, "v0-old");
        let mut host = Fake::new(&plan, &["v1"]).with_running_proxy("v1");
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_health_check_failed")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        assert_eq!(host.restarts, ["v2", "v1"]);
        assert!(
            host.proxy_restarts.is_empty(),
            "agent failure must not disrupt the untouched live proxy"
        );
        assert_eq!(host.proxy_running.as_deref(), Some("v1"));
        assert!(plan.root.join("v0-old").is_dir(), "no pruning on rollback");
        clean(&plan);
    }

    #[test]
    fn proxy_active_without_listener_readiness_rolls_back_agent_and_proxy() {
        let plan = plan();
        seed_version(&plan.root, "v0-old");
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v1");
        host.proxy_good = vec!["v1".into()];
        host.proxy_no_listener = vec!["v2".into()];
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_health_check_failed")
        );
        assert!(
            record
                .error
                .as_deref()
                .unwrap()
                .contains("managed proxy orbit-proxy.service did not become ready on v2")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        assert_eq!(host.restarts, ["v2", "v1"]);
        assert_eq!(host.proxy_restarts, ["v2"]);
        assert_eq!(host.proxy_pid, 200);
        assert_eq!(host.running.as_deref(), Some("v1"));
        assert_eq!(host.proxy_running.as_deref(), Some("v1"));
        assert!(host.proxy_active);
        assert!(plan.root.join("v0-old").is_dir(), "no pruning on rollback");
        clean(&plan);
    }

    #[test]
    fn proxy_remaining_on_stale_binary_or_dropping_during_window_rolls_back() {
        // Case 1: unit stays active and listening, but exe is still the old binary.
        let plan_stale = plan();
        let mut stale_host = Fake::new(&plan_stale, &["v1", "v2"]).with_running_proxy("v1");
        stale_host.proxy_stays_stale = true;
        let record = run(&plan_stale, &mut stale_host).unwrap();
        // Because `proxy_stays_stale` keeps proxy on `v1`, rollback to `v1` succeeds cleanly!
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_health_check_failed")
        );
        assert_eq!(
            runtime::current(&plan_stale.root).unwrap().as_deref(),
            Some("v1")
        );
        clean(&plan_stale);

        // Case 2: proxy passes first readiness check on v2, then crashes during stability window.
        let plan_drop = plan();
        let mut drop_host = Fake::new(&plan_drop, &["v1", "v2"]).with_running_proxy("v1");
        drop_host.proxy_drop_after_ready_checks = Some(1);
        let record = run(&plan_drop, &mut drop_host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RolledBack);
        assert_eq!(
            runtime::current(&plan_drop.root).unwrap().as_deref(),
            Some("v1")
        );
        assert_eq!(drop_host.proxy_restarts, ["v2"]);
        assert_eq!(drop_host.proxy_pid, 200);
        assert_eq!(drop_host.proxy_running.as_deref(), Some("v1"));
        clean(&plan_drop);
    }

    #[test]
    fn proxy_rollback_failure_still_restores_agent_and_reports_rollback_failed() {
        let plan = plan();
        let mut host = Fake::new(&plan, &["v1", "v2"]).with_running_proxy("v1");
        host.proxy_good.clear();
        let record = run(&plan, &mut host).unwrap();
        assert_eq!(record.outcome, InstallOutcome::RollbackFailed);
        assert_eq!(
            record.error_code.as_deref(),
            Some("tool.agent_rollback_failed")
        );
        assert!(
            record
                .error
                .as_deref()
                .unwrap()
                .contains("managed proxy orbit-proxy.service did not come back on v1")
        );
        assert_eq!(runtime::current(&plan.root).unwrap().as_deref(), Some("v1"));
        // Even though proxy failed to recover, the agent WAS brought back on v1 to report it.
        assert_eq!(host.restarts, ["v2", "v1"]);
        assert_eq!(host.running.as_deref(), Some("v1"));
        clean(&plan);
    }
}

//! The agent Tool: the agent installs and updates itself as the core Tool `orbit-agent` (manager
//! `agent`). It comes through `tool.install`, `tool.update` and `tool.converge` with the release
//! Tools' pin (`release: {url, sha256, source}`), and `tool.remove` refuses it (`tool.core`).
//!
//! 1. [`write`] downloads the pinned tarball, checks its SHA-256 before unpacking it, and builds
//!    the next version `/opt/<prefix>-agent/<version>` next to the running version
//!    ([`runtime::build`]).
//! 2. Once the action's result is journaled and its receipt sent, the executor bus starts the swap ([`start`]) in the transient
//!    unit `<prefix>-agent-install.service`, from the running version's binary. The swap ([`swap`])
//!    flips `current`, restarts the agent, and flips back when the new agent does not come up.
//!
//! The heartbeat reports the outcome: `runtime_version` names the version that runs, `sha256` its
//! binary, and `install` the swap's record ([`record_path`]).
//!
//! Ported from the old agent's `commands/agent.rs` (`agent.install`): the pinned digest, the
//! unchanged answer for a pin already in place, the busy refusal and the health-checked rollback.
//! Orbit fetched the binary from its Swamp node over SSH (`workflow-fleet-release-node.yaml`,
//! `observer_fetch`); here the agent fetches it itself, as the release Tools do
//! ([`crate::release`]).

pub mod runtime;
pub mod swap;

use std::cell::RefCell;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use orbit_host::System;
use orbit_proto::{InstallOutcome, InstallRecord};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{ToolError, ToolInput, release, write_file};

/// The agent Tool's manager.
pub const MANAGER: &str = "agent";
/// The agent Tool's package.
pub const PACKAGE: &str = "orbit-agent";
/// The argument that starts the binary as the swap: `orbit-agent agent-install-swap <plan>`.
pub const SWAP_ARG: &str = "agent-install-swap";
const VERSION_MARKER: &str = ".orbit-version";
const SHA256_MARKER: &str = ".orbit-sha256";

/// What the observer writes after each heartbeat it published; the swap reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub pid: u32,
    pub runtime_version: Option<String>,
    pub sent_at: DateTime<Utc>,
}

/// The observer's health file in the agent's state folder.
pub fn health_path(state: &Path) -> PathBuf {
    state.join("heartbeat.json")
}

/// The last swap's record in the agent's state folder.
pub fn record_path(state: &Path) -> PathBuf {
    state.join("agent-install.json")
}

/// The swap plan file for one install, keyed by its id, so two installs never share a plan.
pub fn plan_path(state: &Path, id: Uuid) -> PathBuf {
    state.join(format!("{PLAN_PREFIX}{}.json", id.simple()))
}

const PLAN_PREFIX: &str = "agent-install-plan-";
/// The single shared plan file older agents wrote; swept like an orphan.
const LEGACY_PLAN: &str = "agent-install-plan.json";
/// A plan file older than this belongs to no swap: a swap reads its plan when it starts and ends
/// within minutes.
const ORPHAN_PLAN_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Removes plan files no swap can still need: the legacy shared plan file and per-plan files
/// older than [`ORPHAN_PLAN_AGE`]. A fresh plan file may belong to a swap about to start, so it
/// stays. Returns the removed files.
pub fn sweep_plans(state: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(state) else {
        return Vec::new();
    };
    let now = std::time::SystemTime::now();
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let plan = name.starts_with(PLAN_PREFIX) && name.ends_with(".json");
        if !plan && name != LEGACY_PLAN {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= ORPHAN_PLAN_AGE);
        if (name == LEGACY_PLAN || old) && fs::remove_file(entry.path()).is_ok() {
            removed.push(entry.path());
        }
    }
    removed
}

/// Removes one plan file; a missing file is fine.
pub fn remove_plan(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%err, path = %path.display(), "could not remove the agent install plan");
    }
}

/// Writes `value` as JSON (mode 0600) under a new name, then renames it over `path`.
pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    write_file(path, &serde_json::to_vec(value)?, 0o600)
}

/// The refusal of `tool.remove` and of any turn-off of the agent Tool.
pub fn core_refusal() -> ToolError {
    ToolError::new(
        "tool.core",
        "orbit-agent is the core Tool; it cannot be removed or turned off",
    )
}

/// Whether a Tool is the agent Tool.
pub fn is_agent(input: &ToolInput) -> bool {
    input.manager == MANAGER
}

/// One agent write at a time in this agent; [`ACTIVE_SWAP`] holds the guard across the window
/// between `write` preparing a plan and the swap unit starting (or being abandoned).
static BUSY: Mutex<()> = Mutex::new(());
static ACTIVE_SWAP: Mutex<Option<Uuid>> = Mutex::new(None);

fn active_swap() -> std::sync::MutexGuard<'static, Option<Uuid>> {
    ACTIVE_SWAP
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Releases the in-process swap guard for `id` once its swap was abandoned or its restart wait
/// expired without restarting this process.
pub fn release_swap(id: Uuid) {
    let mut active = active_swap();
    if *active == Some(id) {
        *active = None;
    }
}

thread_local! {
    /// The swap a write on this thread prepared; the executor starts it after the answer is sent.
    static PENDING: RefCell<Option<swap::Plan>> = const { RefCell::new(None) };
}

/// The swap the last action on this thread prepared, if any. Clears it.
pub fn take_pending() -> Option<swap::Plan> {
    PENDING.with(|p| p.borrow_mut().take())
}

/// Where the agent Tool lives on this node.
#[derive(Debug, Clone)]
pub struct Node {
    /// `/opt/<prefix>-agent`, the agent's own folder
    pub runtime: PathBuf,
    pub unit: String,
    pub state: PathBuf,
    /// `<prefix>-agent-install`: the swap's transient unit.
    pub swap_unit: String,
}

/// Whether systemd started this process, as indicated by its per-unit invocation ID.
pub fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// The checked parts of an agent Tool.
struct Pin<'a> {
    version: &'a str,
    release: &'a release::ReleaseInput,
}

fn pin(input: &ToolInput) -> Result<Pin<'_>, ToolError> {
    if input.package != PACKAGE {
        return Err(ToolError::new(
            "tool.package_invalid",
            format!("the agent manager writes only {PACKAGE}"),
        ));
    }
    let release = input.release.as_ref().ok_or_else(|| {
        ToolError::new(
            "tool.release_invalid",
            "the agent Tool needs release {url, sha256, source}",
        )
    })?;
    release.validate()?;
    if release.unit.is_some() {
        return Err(ToolError::new(
            "tool.release_invalid",
            "the agent Tool restarts its own unit; leave release.unit out",
        ));
    }
    let version = input
        .desired_version
        .as_deref()
        .filter(|v| runtime::valid_version(v))
        .ok_or_else(|| {
            ToolError::new(
                "tool.release_invalid",
                "the agent Tool needs an exact desired_version: 1-64 of [A-Za-z0-9._+-]",
            )
        })?;
    Ok(Pin { version, release })
}

/// What [`prepare`] found.
#[derive(Debug, PartialEq)]
enum Staged {
    /// The pinned version already runs.
    Unchanged { version: String },
    /// `<runtime>/<version>` is built; `previous` runs now.
    Ready { previous: String },
}

/// Checks the running version, downloads and checks the pin, and builds its version folder. It
/// changes nothing that runs: only the swap flips `current`.
fn prepare<S: System>(
    system: &S,
    node: &Node,
    exe: &Path,
    input: &ToolInput,
) -> Result<Staged, ToolError> {
    let Pin { version, release } = pin(input)?;
    let root = &node.runtime;
    let running = runtime::version_of(root, exe).ok_or_else(|| {
        ToolError::new(
            "tool.agent_not_in_runtime",
            format!(
                "the agent does not run from {}/<version>/{}",
                root.display(),
                runtime::AGENT
            ),
        )
    })?;
    if read_only(root) {
        return Err(ToolError::new(
            "tool.agent_runtime_read_only",
            format!(
                "{} is read-only here; the host that owns it updates it",
                root.display()
            ),
        ));
    }
    let failed = |what: &str, e: io::Error| {
        ToolError::new("tool.agent_replace_failed", format!("{what}: {e}"))
    };
    if running == version {
        return match runtime::marker(root, version, SHA256_MARKER) {
            Some(sha) if sha == release.sha256 => Ok(Staged::Unchanged { version: running }),
            Some(_) => Err(conflict(version)),
            // A version laid down by node bootstrap or app-dev has no marker yet: the pin is that
            // version only when its binary is the running binary.
            None => {
                let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
                let binary = stage.fetch(system, release)?;
                if runtime::sha256_file(&binary).ok() != runtime::sha256_file(exe).ok() {
                    return Err(conflict(version));
                }
                for (name, value) in [(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)] {
                    write_file(
                        &root.join(version).join(name),
                        format!("{value}\n").as_bytes(),
                        0o644,
                    )
                    .map_err(|e| failed("marker", e))?;
                }
                Ok(Staged::Unchanged { version: running })
            }
        };
    }
    let current = runtime::current(root).map_err(|e| failed("current", e))?;
    if current.as_deref() == Some(version) {
        return Err(ToolError::new(
            "tool.agent_runtime_drift",
            format!("current points at {version} but the agent runs {running}; restart the agent"),
        ));
    }
    let stage = Stage::new(root, version).map_err(|e| failed("stage", e))?;
    let binary = stage.fetch(system, release)?;
    runtime::build(
        root,
        version,
        &binary,
        &[(VERSION_MARKER, version), (SHA256_MARKER, &release.sha256)],
    )
    .map_err(|e| failed("build", e))?;
    Ok(Staged::Ready { previous: running })
}

fn conflict(version: &str) -> ToolError {
    ToolError::new(
        "tool.agent_version_conflict",
        format!("version {version} runs with another digest; pin a new version"),
    )
}

/// A private scratch folder in the agent folder, removed on drop.
struct Stage(PathBuf);

impl Stage {
    fn new(root: &Path, version: &str) -> io::Result<Self> {
        let path = root.join(format!(".{version}.fetch-{}", Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }

    /// Downloads and checks the tarball, unpacks it, and returns the agent binary in it.
    fn fetch<S: System>(
        &self,
        system: &S,
        release: &release::ReleaseInput,
    ) -> Result<PathBuf, ToolError> {
        let tarball = self.0.join("release.tar.gz");
        release::download(system, release, &tarball)?;
        let unpacked = self.0.join("unpacked");
        fs::create_dir(&unpacked)
            .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("unpack: {e}")))?;
        release::unpack(system, release, &tarball, &unpacked)
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_only(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `c` is a valid C string and `stat` is a properly sized out value.
    unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        libc::statvfs(c.as_ptr(), &mut stat) == 0 && stat.f_flag & libc::ST_RDONLY != 0
    }
}

/// One `systemctl` or `systemd-run` call's bound: each asks the manager one thing and returns.
const COMMAND_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

fn quiet(program: &str, args: &[&str]) -> bool {
    let mut command = orbit_command::BoundedCommand::new(program, COMMAND_LIMIT);
    command.args(args).discard_stdout().discard_stderr();
    command.run().is_ok_and(|out| out.success())
}

fn busy() -> ToolError {
    ToolError::new(
        "tool.agent_update_busy",
        "another agent install runs on this node",
    )
}

/// Installs or updates the agent Tool on this node. The swap starts after the answer is sent.
pub fn write(node: &Node, input: &ToolInput) -> Result<Value, ToolError> {
    let _one = BUSY.try_lock().map_err(|_| busy())?;
    if active_swap().is_some() {
        return Err(busy());
    }
    if !under_systemd() {
        return Err(ToolError::new(
            "tool.agent_not_under_systemd",
            "the swap needs the agent's systemd unit",
        ));
    }
    if quiet("systemctl", &["is-active", "--quiet", &node.swap_unit]) {
        return Err(busy());
    }
    let exe = fs::read_link("/proc/self/exe")
        .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("own binary: {e}")))?;
    let sha256 = input.release.as_ref().map(|r| r.sha256.clone());
    let answer = |status: &str, outcome: &str, installed: &str| {
        json!({
            "package": PACKAGE, "manager": MANAGER, "status": status, "outcome": outcome,
            "installed_version": installed, "desired_version": input.desired_version,
            "source_sha256": sha256, "unit": node.unit, "acquired": outcome == "applied",
        })
    };
    match prepare(&orbit_host::NodeSystem::new(), node, &exe, input)? {
        Staged::Unchanged { version } => {
            let mut out = answer("installed", "unchanged", &version);
            out["binary_sha256"] = json!(runtime::sha256_file(&exe).ok());
            Ok(out)
        }
        Staged::Ready { previous } => {
            let plan = swap::Plan {
                id: Uuid::new_v4(),
                root: node.runtime.clone(),
                version: input.desired_version.clone().unwrap_or_default(),
                previous: previous.clone(),
                unit: node.unit.clone(),
                state: node.state.clone(),
            };
            for old in sweep_plans(&node.state) {
                tracing::info!(path = %old.display(), "removed an orphaned agent install plan");
            }
            write_json(&plan_path(&node.state, plan.id), &plan)
                .map_err(|e| ToolError::new("tool.agent_replace_failed", format!("plan: {e}")))?;
            *active_swap() = Some(plan.id);
            let mut out = answer("swapping", "applied", &previous);
            out["install_id"] = json!(plan.id);
            out["swap_unit"] = json!(format!("{}.service", node.swap_unit));
            PENDING.with(|p| *p.borrow_mut() = Some(plan));
            Ok(out)
        }
    }
}

/// Starts the swap in its transient unit, from the running version's binary. Runs after the
/// action's answer is sent. A swap that cannot start leaves the running version, records why and
/// removes its plan file. Returns whether the swap started.
pub fn start(node: &Node, plan: &swap::Plan) -> bool {
    start_with(node, plan, |command| {
        // systemd starts the swap in its own unit, outside this process group: `systemd-run` returns once it has started.
        let mut bounded = orbit_command::BoundedCommand::new(command.get_program(), COMMAND_LIMIT);
        bounded
            .args(command.get_args())
            .discard_stdout()
            .discard_stderr();
        match bounded.run() {
            Ok(out) => Ok(out.status),
            Err(orbit_command::Error::Spawn(err)) => Err(err),
            Err(err) => Err(io::Error::other(err.to_string())),
        }
    })
}

/// The `systemd-run` command that starts `plan`'s swap with its own plan file.
fn swap_command(node: &Node, plan: &swap::Plan) -> Command {
    let mut command = Command::new("systemd-run");
    command
        .arg(format!("--unit={}", node.swap_unit))
        .args(["--collect", "--quiet", "--property=Type=exec"])
        .arg(runtime::agent(&plan.root, &plan.previous))
        .arg(SWAP_ARG)
        .arg(plan_path(&node.state, plan.id));
    command
}

/// [`start`] with `run` carrying out the `systemd-run` command.
fn start_with(
    node: &Node,
    plan: &swap::Plan,
    run: impl FnOnce(&mut Command) -> io::Result<std::process::ExitStatus>,
) -> bool {
    let started = run(&mut swap_command(node, plan));
    match started {
        Ok(status) if status.success() => {
            tracing::info!(id = %plan.id, version = %plan.version, unit = %node.swap_unit, "agent swap started");
            true
        }
        other => {
            tracing::error!(?other, "agent swap did not start");
            abandon(
                node,
                plan,
                "tool.agent_swap_start_failed",
                &format!("systemd-run ended with {other:?}"),
            );
            false
        }
    }
}

/// Records that `plan`'s swap never started, so the running version stays, and removes its plan
/// file. The heartbeat reports the record under the plan's install id.
pub fn abandon(node: &Node, plan: &swap::Plan, code: &str, reason: &str) {
    swap::store(
        plan,
        &InstallRecord {
            id: plan.id,
            version: plan.version.clone(),
            previous: plan.previous.clone(),
            outcome: InstallOutcome::RolledBack,
            error: Some(format!("{code}: {reason}")),
            error_code: Some(code.into()),
            at: Utc::now(),
        },
    );
    remove_plan(&plan_path(&node.state, plan.id));
    release_swap(plan.id);
}

#[cfg(test)]
mod tests;

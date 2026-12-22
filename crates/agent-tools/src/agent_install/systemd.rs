//! The agent Tool on Linux: systemd starts the swap in the transient unit `<prefix>-agent-install.service` and the swap
//! reads the agent's unit through `systemctl` and its binary through `/proc`.

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

use super::swap::{self, Host, ManagedProxy, Plan, output, quiet};
use super::{Health, Node, SWAP_ARG, plan_path, runtime, start_with};
use crate::ToolError;

/// Timeout for one TCP connect readiness probe against the managed proxy listener.
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether systemd started this process, as indicated by its per-unit invocation ID.
pub fn under_systemd() -> bool {
    std::env::var_os("INVOCATION_ID").is_some()
}

/// The swap needs the agent's systemd unit.
pub(super) fn ready(_node: &Node) -> Result<(), ToolError> {
    if under_systemd() {
        Ok(())
    } else {
        Err(ToolError::new(
            "tool.agent_not_under_systemd",
            "the swap needs the agent's systemd unit",
        ))
    }
}

/// Whether an earlier swap's unit still runs.
pub(super) fn swap_running(node: &Node) -> bool {
    quiet("systemctl", &["is-active", "--quiet", &node.swap_unit])
}

/// This process's binary.
pub(super) fn own_exe() -> io::Result<PathBuf> {
    std::fs::read_link("/proc/self/exe")
}

/// Linux activates versions by flipping `<root>/current -> <version>`.
pub(super) const ACTIVATION_MODE: runtime::ActivationMode = runtime::ActivationMode::Versioned;

/// Linux has no code signature to check: the tarball's digest, and for a manifest pin its component, platform and
/// executable digest, are checked before this runs (`tarball::ReleaseInput::check_manifest`, `check_binary`).
pub(super) fn verify_binary(_binary: &Path) -> Result<(), ToolError> {
    Ok(())
}

/// Linux never installs macOS `.app` bundles.
pub(super) fn verify_app_bundle(_app_dir: &Path) -> Result<(), ToolError> {
    Err(ToolError::new(
        "tool.release_layout_mismatch",
        "macOS Orbit Agent.app bundles are not supported on Linux",
    ))
}

/// The swap's job as the answer names it.
pub(super) fn swap_job(node: &Node) -> String {
    format!("{}.service", node.swap_unit)
}

/// Starts the swap in its transient unit, from the running version's binary. Runs after the
/// action's answer is sent. A swap that cannot start leaves the running version, records why and
/// removes its plan file. Returns whether the swap started.
pub fn start(node: &Node, plan: &Plan) -> bool {
    // systemd starts the swap in its own unit, outside this process group: `systemd-run` returns once it has started.
    start_with(node, plan, swap_command(node, plan), super::run_bounded)
}

/// The `systemd-run` command that starts `plan`'s swap with its own plan file.
pub(super) fn swap_command(node: &Node, plan: &Plan) -> Command {
    let mut command = Command::new("systemd-run");
    command
        .arg(format!("--unit={}", node.swap_unit))
        .args(["--collect", "--quiet", "--property=Type=exec"])
        .arg(runtime::agent(&plan.root, &plan.previous))
        .arg(SWAP_ARG)
        .arg(plan_path(&node.state, plan.id));
    command
}

/// The swap's view of this node.
pub(super) fn swap_host(plan: &Plan) -> System {
    System {
        state: plan.state.clone(),
        proxy_unit: proxy_unit_for(&plan.unit),
        previous_proxy: None,
    }
}

/// systemd collects the transient unit; nothing is left to clean up.
pub(super) fn swap_ended(_plan: &Plan) {}

/// systemd collects the transient unit of an interrupted swap too.
pub(super) fn swap_recovered(_node: &Node) {}

/// Sibling egress proxy unit for `<prefix>-agent.service` (`<prefix>-proxy.service`).
fn proxy_unit_for(agent_unit: &str) -> Option<String> {
    agent_unit
        .strip_suffix("-agent.service")
        .map(|prefix| format!("{prefix}-proxy.service"))
}

/// Parses `systemctl show --property=ExecStart --value <unit>` for an Orbit-managed egress proxy
/// bound to `root`'s `current/bin/orbit-agent` binary, returning its `--listen` [`SocketAddr`].
///
/// Rejects multi-command units, unrelated binaries, other agent folders, pinned non-`current`
/// binary paths, non-`proxy` subcommands, and missing/invalid `--listen` addresses so unrelated
/// services are never touched.
pub(crate) fn parse_managed_proxy_exec_start(root: &Path, raw: &str) -> Option<SocketAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\n') {
        return None;
    }
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?.trim();
    let mut path_field = None;
    let mut argv_field = None;
    for part in inner.split(" ; ") {
        let Some((key, value)) = part.trim().split_once('=') else {
            continue;
        };
        match key.trim() {
            "path" => path_field = Some(value.trim()),
            "argv[]" => argv_field = Some(value.trim()),
            _ => {}
        }
    }
    let path = path_field?;
    let expected = root.join("current").join(runtime::AGENT);
    let expected_canon = std::fs::canonicalize(root)
        .ok()
        .map(|canon| canon.join("current").join(runtime::AGENT));
    let path_matches = Path::new(path) == expected
        || expected_canon
            .as_deref()
            .is_some_and(|canon| Path::new(path) == canon);
    if !path_matches {
        return None;
    }
    let argv: Vec<&str> = argv_field?.split_ascii_whitespace().collect();
    if argv.first().copied() != Some(path) || argv.get(1).copied() != Some("proxy") {
        return None;
    }
    let mut i = 2;
    while i < argv.len() {
        let arg = argv[i];
        let raw_addr = if let Some(inline) = arg.strip_prefix("--listen=") {
            Some(inline)
        } else if arg == "--listen" {
            i += 1;
            argv.get(i).copied()
        } else {
            None
        };
        if let Some(raw_addr) = raw_addr {
            return raw_addr.parse::<SocketAddr>().ok().filter(|a| a.port() > 0);
        }
        i += 1;
    }
    None
}

/// Verifies that a previously running proxy process's `/proc/<pid>/exe` belongs to `root`.
///
/// Returns `Some(Some(version))` when the binary is live under `<root>/<version>/bin/orbit-agent`,
/// `Some(None)` when it was an Orbit binary under `root` that has since been unlinked (` (deleted)`),
/// and `None` for any unrelated executable.
pub(crate) fn managed_proxy_exe_version(root: &Path, exe: &Path) -> Option<Option<String>> {
    if let Some(version) = runtime::version_for_root(root, exe) {
        return Some(Some(version));
    }
    let stripped = exe.to_str()?.strip_suffix(" (deleted)")?;
    let stripped_path = Path::new(stripped);
    if runtime::version_of(root, stripped_path).is_some() {
        return Some(None);
    }
    let canon_root = std::fs::canonicalize(root).ok()?;
    runtime::version_of(&canon_root, stripped_path).map(|_| None)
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

/// A handle to the accepting process before HUP. The PID may change in
/// systemd before the external probes finish. A pidfd cannot be redirected
/// to an unrelated process if the original exits and its PID is recycled.
pub struct ProxyHandover {
    pid: u32,
    fd: OwnedFd,
}

impl ProxyHandover {
    /// Capture the previous process before dispatching the reload.
    pub fn open(pid: u32) -> io::Result<Self> {
        let process =
            Pid::from_raw(pid as i32).ok_or_else(|| io::Error::other("missing proxy PID"))?;
        let fd = pidfd_open(process, PidfdFlags::empty())?;
        Ok(Self { pid, fd })
    }

    /// The new main process passed both external checks. Release the old
    /// accept loops, leaving its connection tasks to drain.
    pub fn commit(self) -> io::Result<()> {
        pidfd_send_signal(self.fd, Signal::USR1)?;
        Ok(())
    }

    /// Resume the original main process directly, even if its child is stuck.
    pub fn resume(self) -> io::Result<()> {
        pidfd_send_signal(self.fd, Signal::USR2)?;
        Ok(())
    }
}

/// The real node: systemd and `/proc`.
pub(super) struct System {
    state: PathBuf,
    proxy_unit: Option<String>,
    previous_proxy: Option<ProxyHandover>,
}

impl Host for System {
    fn restart(&mut self, unit: &str) -> bool {
        // A start limit hit by earlier restarts must not fail a valid binary.
        quiet("systemctl", &["reset-failed", unit]);
        quiet("systemctl", &["restart", unit])
    }

    fn replace_proxy(&mut self, unit: &str) -> bool {
        let Some(pid) = self.main_pid(unit) else {
            return false;
        };
        let Ok(previous) = ProxyHandover::open(pid) else {
            return false;
        };
        if self.main_pid(unit) != Some(pid) {
            return false;
        }
        self.previous_proxy = Some(previous);
        quiet("systemctl", &["reload", unit])
    }

    fn commit_proxy(&mut self, unit: &str) {
        if let Some(previous) = self.previous_proxy.take()
            && self.main_pid(unit).is_some_and(|pid| pid != previous.pid)
            && let Err(error) = previous.commit()
        {
            tracing::warn!(%error, "previous proxy will retire at its handover deadline");
        }
    }

    fn resume_proxy(&mut self, unit: &str) -> Option<u32> {
        let previous = self.previous_proxy.take()?;
        let pid = previous.pid;
        if self.main_pid(unit) != Some(pid) {
            previous.resume().ok()?;
        }
        Some(pid)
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
        swap::read_health(&self.state)
    }

    fn running_exes(&mut self) -> io::Result<Vec<PathBuf>> {
        let mut exes = proc_exes(Path::new("/proc"))?;
        if let Some(proxy_unit) = self.proxy_unit.clone()
            && let Some(pid) = self.main_pid(&proxy_unit)
            && let Some(exe) = self.exe(pid)
        {
            exes.push(exe);
        }
        Ok(exes)
    }

    fn managed_proxy(&mut self, root: &Path) -> Option<ManagedProxy> {
        let proxy_unit = self.proxy_unit.clone()?;
        if !self.active(&proxy_unit) {
            return None;
        }
        let pid = self.main_pid(&proxy_unit)?;
        let exec_start = output(
            "systemctl",
            &["show", "--property=ExecStart", "--value", &proxy_unit],
        )?;
        let listen_addr = parse_managed_proxy_exec_start(root, &exec_start)?;
        let exe = self.exe(pid)?;
        let previous_version = managed_proxy_exe_version(root, &exe)?;
        Some(ManagedProxy {
            unit: proxy_unit,
            listen_addr,
            previous_version,
        })
    }

    fn tcp_ready(&mut self, addr: SocketAddr) -> bool {
        TcpStream::connect_timeout(&addr, PROXY_CONNECT_TIMEOUT).is_ok()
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
    use uuid::Uuid;

    #[test]
    fn proxy_unit_and_proc_exes_helpers() {
        assert_eq!(
            proxy_unit_for("orbit-agent.service").as_deref(),
            Some("orbit-proxy.service")
        );
        assert_eq!(
            proxy_unit_for("orbit-alt-agent.service").as_deref(),
            Some("orbit-alt-proxy.service")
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
    }

    #[test]
    fn managed_proxy_exec_start_and_exe_filters() {
        let root = Path::new("/opt/orbit-agent");
        let standard = "{ path=/opt/orbit-agent/current/bin/orbit-agent ; \
            argv[]=/opt/orbit-agent/current/bin/orbit-agent proxy --listen 10.253.2.1:3128 --cidr 10.253.2.0/24 ; \
            ignore_errors=no ; start_time=[n/a] ; stop_time=[n/a] ; pid=0 ; code=(null) ; status=0/0 }";
        assert_eq!(
            parse_managed_proxy_exec_start(root, standard),
            Some("10.253.2.1:3128".parse().unwrap())
        );

        let inline_with_upstream = "{ path=/opt/orbit-agent/current/bin/orbit-agent ; \
            argv[]=/opt/orbit-agent/current/bin/orbit-agent proxy --listen=10.253.4.1:3128 --cidr=10.253.4.0/24 --upstream-proxy http://10.253.0.1:3128 ; \
            ignore_errors=no }";
        assert_eq!(
            parse_managed_proxy_exec_start(root, inline_with_upstream),
            Some("10.253.4.1:3128".parse().unwrap())
        );

        // Unrelated binary, other prefix, pinned non-current version, non-proxy subcommand,
        // missing/invalid listen, or multi-line ExecStart must all be rejected.
        for rejected in [
            "",
            "{ path=/usr/sbin/squid ; argv[]=/usr/sbin/squid -N ; ignore_errors=no }",
            "{ path=/opt/orbit-alt-agent/current/bin/orbit-agent ; argv[]=/opt/orbit-alt-agent/current/bin/orbit-agent proxy --listen 10.253.2.1:3128 ; ignore_errors=no }",
            "{ path=/opt/orbit-agent/v1/bin/orbit-agent ; argv[]=/opt/orbit-agent/v1/bin/orbit-agent proxy --listen 10.253.2.1:3128 ; ignore_errors=no }",
            "{ path=/opt/orbit-agent/current/bin/orbit-agent ; argv[]=/opt/orbit-agent/current/bin/orbit-agent ai-forwarder ; ignore_errors=no }",
            "{ path=/opt/orbit-agent/current/bin/orbit-agent ; argv[]=/opt/orbit-agent/current/bin/orbit-agent proxy --cidr 10.253.2.0/24 ; ignore_errors=no }",
            "{ path=/opt/orbit-agent/current/bin/orbit-agent ; argv[]=/opt/orbit-agent/current/bin/orbit-agent proxy --listen 10.253.2.1:0 ; ignore_errors=no }",
            "{ path=/opt/orbit-agent/current/bin/orbit-agent ; argv[]=/opt/orbit-agent/current/bin/orbit-agent proxy --listen 10.253.2.1:3128 }\n{ path=/bin/true ; argv[]=/bin/true }",
        ] {
            assert_eq!(
                parse_managed_proxy_exec_start(root, rejected),
                None,
                "should reject {rejected:?}"
            );
        }

        // Running executable ownership check: accepts live or unlinked binaries under `root`,
        // rejects unrelated executables.
        assert_eq!(
            managed_proxy_exe_version(root, Path::new("/opt/orbit-agent/v1/bin/orbit-agent")),
            Some(Some("v1".into()))
        );
        assert_eq!(
            managed_proxy_exe_version(
                root,
                Path::new("/opt/orbit-agent/v0/bin/orbit-agent (deleted)")
            ),
            Some(None)
        );
        assert_eq!(
            managed_proxy_exe_version(root, Path::new("/usr/sbin/squid")),
            None
        );
        assert_eq!(
            managed_proxy_exe_version(root, Path::new("/opt/other-agent/v1/bin/orbit-agent")),
            None
        );
    }
}

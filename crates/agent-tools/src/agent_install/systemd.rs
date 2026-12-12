//! The agent Tool on Linux: systemd starts the swap in the transient unit `<prefix>-agent-install.service` and the swap
//! reads the agent's unit through `systemctl` and its binary through `/proc`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::swap::{self, Host, Plan, output, quiet};
use super::{Health, Node, SWAP_ARG, plan_path, runtime, start_with};
use crate::ToolError;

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

/// Linux checks the tarball's digest only.
pub(super) fn verify_binary(_binary: &Path) -> Result<(), ToolError> {
    Ok(())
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

/// The real node: systemd and `/proc`.
pub(super) struct System {
    state: PathBuf,
    proxy_unit: Option<String>,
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
}

//! The agent Tool on macOS: the agent runs as the LaunchDaemon `dev.hardimpact.orbit-agent` (or `ORBIT_AGENT_UNIT`)
//! from `/opt/orbit-agent/current/bin/orbit-agent`, the same layout as Linux.
//!
//! `launchctl kickstart -k` ends the agent's whole process group, so the swap cannot be a child of the agent. It runs as
//! its own one-shot LaunchDaemon `<unit>-install`, bootstrapped from a plist in the agent's state folder, from the
//! running version's binary. The swap reads the agent's job through `launchctl print` and process binaries through
//! `proc_pidpath`. A new binary must pass Apple Developer ID Application verification (team `9SVJ4SYB9B`,
//! identifier `dev.hardimpact.orbit-agent`, hardened runtime, secure timestamp, zero entitlements) before it is
//! built in, so an arm64 Mac never activates an unsigned, tampered, or ad-hoc agent.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use super::swap::{self, Host, Plan, output, quiet};
use super::{Health, Node, SWAP_ARG, abandon, plan_path, runtime, start_with};
use crate::{ToolError, write_file};

/// The agent's LaunchDaemon label when `ORBIT_AGENT_UNIT` is not set.
pub const DEFAULT_UNIT: &str = "dev.hardimpact.orbit-agent";
/// Orbit.app's bundle identifier used for macOS Login Items & Extensions attribution.
const ASSOCIATED_BUNDLE_ID: &str = "dev.hardimpact.orbit";
/// The agent's own folder on macOS.
pub const RUNTIME: &str = "/opt/orbit-agent";
/// Where the swap logs when the folder exists; otherwise it logs in the agent's state folder.
const LOG_DIR: &str = "/Library/Logs/Orbit";
const LOG_FILE: &str = "agent-install-swap.log";
/// How long a booted-out swap job may take to leave launchd before the new one is bootstrapped.
const BOOTOUT_WAIT: Duration = Duration::from_secs(5);

/// The agent's LaunchDaemon label: `ORBIT_AGENT_UNIT`, or [`DEFAULT_UNIT`].
pub fn unit() -> String {
    std::env::var("ORBIT_AGENT_UNIT")
        .ok()
        .filter(|unit| valid_label(unit))
        .unwrap_or_else(|| DEFAULT_UNIT.to_owned())
}

/// A launchd label Orbit uses: 1 to 128 of `[A-Za-z0-9._-]`, starting with a letter or digit.
fn valid_label(label: &str) -> bool {
    (1..=128).contains(&label.len())
        && label.starts_with(|c: char| c.is_ascii_alphanumeric())
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Where the agent Tool lives on this Mac, with the agent's state folder `state`.
pub fn node(state: &Path) -> Node {
    let unit = unit();
    Node {
        runtime: PathBuf::from(RUNTIME),
        swap_unit: format!("{unit}-install"),
        unit,
        state: state.to_owned(),
    }
}

/// This process's binary, resolved: launchd starts the agent through `current`, and the version is the folder that
/// link points at.
pub fn own_exe() -> io::Result<PathBuf> {
    std::fs::canonicalize(std::env::current_exe()?)
}

/// The swap needs launchd to run this process as the agent's LaunchDaemon; an agent started another way (such as a
/// legacy `/Applications/Orbit.app` install or a developer's own run) would get a swap launchd never restarts.
pub(super) fn ready(node: &Node) -> Result<(), ToolError> {
    let service = print(&node.unit);
    if service.as_ref().and_then(|s| s.pid) == Some(std::process::id()) {
        return Ok(());
    }
    Err(ToolError::new(
        "tool.agent_not_under_launchd",
        format!(
            "the swap needs the agent to run as the LaunchDaemon {} from {}/current/{}",
            node.unit,
            node.runtime.display(),
            runtime::AGENT
        ),
    ))
}

/// Whether an earlier swap's job still runs.
pub(super) fn swap_running(node: &Node) -> bool {
    print(&node.swap_unit).is_some_and(|service| service.running())
}

/// macOS activates verified Developer ID binaries at the fixed `/opt/orbit-agent/live/bin/orbit-agent`
/// path while keeping `current -> live` stable for the LaunchDaemon plist.
pub(super) const ACTIVATION_MODE: runtime::ActivationMode = runtime::ActivationMode::FixedLive;

/// Requires a valid Apple Developer ID Application signature matching the Darwin Technician
/// signing policy on the unpacked binary before it is built into the runtime folder.
pub(super) fn verify_binary(binary: &Path) -> Result<(), ToolError> {
    super::macos_signature::verify_binary(binary)
}

/// The swap's job as the answer names it.
pub(super) fn swap_job(node: &Node) -> String {
    node.swap_unit.clone()
}

/// The swap job's plist in the agent's state folder.
pub fn plist_path(state: &Path, swap_unit: &str) -> PathBuf {
    state.join(format!("{swap_unit}.plist"))
}

fn log_path(state: &Path) -> PathBuf {
    let dir = Path::new(LOG_DIR);
    if dir.is_dir() {
        dir.join(LOG_FILE)
    } else {
        state.join(LOG_FILE)
    }
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The one-shot LaunchDaemon that runs `plan`'s swap from the running version's binary with its own plan file.
fn swap_plist(node: &Node, plan: &Plan, log: &Path) -> String {
    let program = runtime::agent(&plan.root, &plan.previous);
    let plan_file = plan_path(&node.state, plan.id);
    let arguments = [
        program.to_string_lossy(),
        SWAP_ARG.into(),
        plan_file.to_string_lossy(),
    ]
    .iter()
    .map(|arg| format!("        <string>{}</string>\n", xml_escape(arg)))
    .collect::<String>();
    let log = xml_escape(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{ASSOCIATED_BUNDLE_ID}</string>
    </array>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(&node.swap_unit),
    )
}

/// The `launchctl bootstrap` command that loads the swap job's plist.
fn swap_command(plist: &Path) -> Command {
    let mut command = Command::new("launchctl");
    command.args(["bootstrap", "system"]).arg(plist);
    command
}

/// Starts the swap as its own one-shot LaunchDaemon, from the running version's binary. Runs after the action's answer
/// is sent. A swap that cannot start leaves the running version, records why and removes its plan file. Returns whether
/// the swap started.
pub fn start(node: &Node, plan: &Plan) -> bool {
    let plist = plist_path(&node.state, &node.swap_unit);
    let body = swap_plist(node, plan, &log_path(&node.state));
    if let Err(err) = write_file(&plist, body.as_bytes(), 0o644) {
        tracing::error!(%err, "could not write the agent swap plist");
        abandon(
            node,
            plan,
            "tool.agent_swap_start_failed",
            &format!("swap plist: {err}"),
        );
        return false;
    }
    // A finished swap stays loaded; it leaves launchd before the next one loads. Not loaded is fine.
    let target = format!("system/{}", node.swap_unit);
    quiet("launchctl", &["bootout", &target]);
    let deadline = Instant::now() + BOOTOUT_WAIT;
    while print(&node.swap_unit).is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    let started = start_with(node, plan, swap_command(&plist), super::run_bounded);
    if !started {
        remove_plist(&plist);
    }
    started
}

fn remove_plist(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(%err, path = %path.display(), "could not remove the agent swap plist");
    }
}

/// The swap's view of this Mac.
pub(super) fn swap_host(plan: &Plan) -> LaunchdHost {
    LaunchdHost {
        state: plan.state.clone(),
    }
}

/// Removes the swap job's plist; the loaded job is booted out by the next swap.
pub(super) fn swap_ended(plan: &Plan) {
    remove_plist(&plist_path(&plan.state, &format!("{}-install", plan.unit)));
}

/// Removes an interrupted swap's stale plist.
pub(super) fn swap_recovered(node: &Node) {
    remove_plist(&plist_path(&node.state, &node.swap_unit));
}

/// What `launchctl print system/<label>` says about a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// `running`, `not running`, `spawn scheduled`, ...
    pub state: Option<String>,
    pub pid: Option<u32>,
}

impl Service {
    pub fn running(&self) -> bool {
        self.state.as_deref() == Some("running")
    }
}

/// Reads the job's own top-level `state` and `pid` from `launchctl print` output. Nested blocks (endpoints, event
/// triggers) are indented further and are skipped.
pub fn parse_print(text: &str) -> Service {
    let mut service = Service {
        state: None,
        pid: None,
    };
    for line in text.lines() {
        let Some(top) = line.strip_prefix('\t') else {
            continue;
        };
        if top.starts_with(['\t', ' ']) {
            continue;
        }
        let Some((key, value)) = top.split_once(" = ") else {
            continue;
        };
        match key.trim() {
            "state" => service.state = Some(value.trim().to_owned()),
            "pid" => service.pid = value.trim().parse().ok().filter(|pid| *pid > 0),
            _ => {}
        }
    }
    service
}

/// The system domain's job `label`, or `None` when launchd does not know it.
fn print(label: &str) -> Option<Service> {
    output("launchctl", &["print", &format!("system/{label}")]).map(|text| parse_print(&text))
}

/// The binary of a process, resolved.
fn pid_path(pid: u32) -> Option<PathBuf> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let size = u32::try_from(buffer.len()).ok()?;
    // SAFETY: `buffer` is writable for `size` bytes and outlives the call.
    let written = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
    let written = usize::try_from(written).ok().filter(|n| *n > 0)?;
    buffer.truncate(written);
    let path = PathBuf::from(OsString::from_vec(buffer));
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

/// Every process id on this Mac.
fn all_pids() -> io::Result<Vec<u32>> {
    // SAFETY: a null buffer of size 0 asks only for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let count = usize::try_from(count)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(io::Error::last_os_error)?;
    // Room for processes started since the count.
    let mut pids: Vec<libc::c_int> = vec![0; count + 64];
    let bytes = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice()))
        .map_err(|_| io::Error::other("too many processes"))?;
    // SAFETY: `pids` is writable for `bytes` bytes and outlives the call.
    let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let listed = usize::try_from(listed).map_err(|_| io::Error::last_os_error())?;
    pids.truncate(listed.min(pids.len()));
    Ok(pids
        .into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .collect())
}

/// The real Mac: launchd and `proc_pidpath`.
pub struct LaunchdHost {
    state: PathBuf,
}

impl Host for LaunchdHost {
    fn restart(&mut self, unit: &str) -> bool {
        quiet("launchctl", &["kickstart", "-k", &format!("system/{unit}")])
    }

    fn main_pid(&mut self, unit: &str) -> Option<u32> {
        print(unit)?.pid
    }

    fn active(&mut self, unit: &str) -> bool {
        print(unit).is_some_and(|service| service.running())
    }

    fn exe(&mut self, pid: u32) -> Option<PathBuf> {
        pid_path(pid)
    }

    fn health(&mut self) -> Option<Health> {
        swap::read_health(&self.state)
    }

    fn running_exes(&mut self) -> io::Result<Vec<PathBuf>> {
        Ok(all_pids()?.into_iter().filter_map(pid_path).collect())
    }

    fn verify_fixed_binary(&mut self, binary: &Path) -> Result<(), ToolError> {
        verify_binary(binary)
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

    const RUNNING: &str = "system/dev.hardimpact.orbit-agent = {
\tactive count = 1
\tpath = /Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist
\ttype = LaunchDaemon
\tstate = running

\tprogram = /opt/orbit-agent/current/bin/orbit-agent
\targuments = {
\t\t/opt/orbit-agent/current/bin/orbit-agent
\t}

\tdefault environment = {
\t\tPATH => /usr/bin:/bin:/usr/sbin:/sbin
\t}

\tendpoints = {
\t\t\"dev.hardimpact.orbit-agent\" = {
\t\t\tport = 0x1234
\t\t\tactive = 0
\t\t\tstate = idle
\t\t}
\t}

\tpid = 4242
\timmediate reason = speculative
\tlast exit code = (never exited)
}
";

    #[test]
    fn a_running_job_has_its_state_and_pid() {
        let service = parse_print(RUNNING);
        assert_eq!(service.state.as_deref(), Some("running"));
        assert_eq!(service.pid, Some(4242));
        assert!(service.running());
    }

    #[test]
    fn a_stopped_job_has_no_pid() {
        let text = "system/dev.hardimpact.orbit-agent-install = {
\tactive count = 0
\tstate = not running
\tlast exit code = 0
\tjob state = exited
}
";
        let service = parse_print(text);
        assert_eq!(service.state.as_deref(), Some("not running"));
        assert_eq!(service.pid, None);
        assert!(!service.running());
    }

    #[test]
    fn a_spawning_job_is_not_running_yet() {
        let text = "system/dev.hardimpact.orbit-agent = {
\tstate = spawn scheduled
\tpid = 0
}
";
        let service = parse_print(text);
        assert_eq!(service.state.as_deref(), Some("spawn scheduled"));
        assert_eq!(service.pid, None);
        assert!(!service.running());
    }

    #[test]
    fn a_missing_job_reports_nothing() {
        let service = parse_print("Could not find service \"x\" in domain for system\n");
        assert_eq!(
            service,
            Service {
                state: None,
                pid: None
            }
        );
        assert!(!service.running());
    }

    #[test]
    fn labels_are_checked() {
        for ok in [DEFAULT_UNIT, "dev.hardimpact.orbit-agent-2", "a_b"] {
            assert!(valid_label(ok), "{ok}");
        }
        for bad in ["", "-x", "a b", "a/b", "a\"b", &"a".repeat(129)] {
            assert!(!valid_label(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_swap_job_runs_the_previous_binary_with_its_plan() {
        let state = PathBuf::from("/Library/Application Support/Orbit/agent");
        let node = Node {
            runtime: PathBuf::from(RUNTIME),
            unit: DEFAULT_UNIT.into(),
            state: state.clone(),
            swap_unit: format!("{DEFAULT_UNIT}-install"),
        };
        let plan = Plan {
            id: Uuid::new_v4(),
            root: node.runtime.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: node.unit.clone(),
            state: state.clone(),
            target_mode: runtime::ActivationMode::FixedLive,
            previous_mode: runtime::ActivationMode::FixedLive,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let log = Path::new("/Library/Logs/Orbit/agent-install-swap.log");
        let plist = swap_plist(&node, &plan, log);
        assert!(plist.contains("<string>dev.hardimpact.orbit-agent-install</string>"));
        assert!(
            plist.contains(
                "<key>AssociatedBundleIdentifiers</key>\n    <array>\n        <string>dev.hardimpact.orbit</string>\n    </array>"
            ),
            "{plist}"
        );
        let program = format!(
            "        <string>/opt/orbit-agent/v1/bin/orbit-agent</string>\n        <string>{SWAP_ARG}</string>\n        <string>{}</string>\n",
            plan_path(&state, plan.id).display()
        );
        assert!(plist.contains(&program), "{plist}");
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <false/>"));
        assert_eq!(plist.matches(&*log.to_string_lossy()).count(), 2);
        assert_eq!(
            plist_path(&state, &node.swap_unit),
            state.join("dev.hardimpact.orbit-agent-install.plist")
        );
        let command = swap_command(&plist_path(&state, &node.swap_unit));
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[..2], ["bootstrap", "system"]);
        // The swap removes the plist named after the agent's unit.
        assert_eq!(
            plist_path(&plan.state, &format!("{}-install", plan.unit)),
            plist_path(&state, &node.swap_unit)
        );
    }

    #[test]
    fn xml_is_escaped() {
        assert_eq!(xml_escape("a&b<c>\"'"), "a&amp;b&lt;c&gt;&quot;&apos;");
    }

    #[test]
    fn this_process_and_its_binary_are_listed() {
        let pids = all_pids().unwrap();
        assert!(pids.contains(&std::process::id()));
        assert_eq!(
            pid_path(std::process::id()),
            Some(std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap())
        );
    }

    #[test]
    fn an_unsigned_binary_is_refused() {
        let dir = std::env::temp_dir().join(format!("orbit-codesign-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let binary = dir.join("orbit-agent");
        std::fs::write(&binary, "#!/bin/sh\n").unwrap();
        let err = verify_binary(&binary).unwrap_err();
        assert_eq!(err.code, "tool.agent_signature_invalid");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! The agent Tool on macOS: the agent runs as the LaunchDaemon `dev.hardimpact.orbit-agent` (or `ORBIT_AGENT_UNIT`)
//! from `/opt/orbit-agent/current/bin/orbit-agent`, the same layout as Linux.
//!
//! `launchctl kickstart -k` ends the agent's whole process group, so the swap cannot be a child of the agent. It runs as
//! its own one-shot LaunchDaemon `<unit>-install`, bootstrapped from a plist in the agent's state folder, from the
//! running version's binary. The swap reads the agent's job through `launchctl print` and process binaries through
//! `proc_pidpath`. A new binary must pass Apple Developer ID Application verification (matching
//! the running binary's TeamIdentifier or `ORBIT_APPLE_TEAM_ID`,
//! approved Agent identifier, hardened runtime, secure timestamp, zero entitlements) before it is
//! built in, so an arm64 Mac never activates an unsigned, tampered, or ad-hoc agent.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, lchown};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use orbit_command::{BoundedCommand, Overflow};
use uuid::Uuid;

use super::swap::{self, Host, Plan, output, quiet};
use super::{Health, Node, SWAP_ARG, abandon, plan_path, runtime, start_with};
use crate::{ToolError, write_file};

/// The agent's LaunchDaemon label when `ORBIT_AGENT_UNIT` is not set.
pub const DEFAULT_UNIT: &str = "dev.hardimpact.orbit-agent";
const LEGACY_UNIT: &str = "dev.hardimpact.orbit-agent";
const NEW_UNIT: &str = "dev.hardimpact.orbit.agent";
const LEGACY_HELPER: &str = "dev.hardimpact.orbit-agent-install";
// A hard link to the staged plist distinguishes an interrupted swap from
// two independently installed jobs. launchd ignores this non-plist name.
const RELABEL_STAGE: &str = ".orbit-agent-relabel";
/// Orbit Agent's bundle identifier used for macOS Login Items & Extensions attribution.
const ASSOCIATED_BUNDLE_ID: &str = "dev.hardimpact.orbit-agent";
/// The agent's own folder on macOS.
pub const RUNTIME: &str = "/opt/orbit-agent";
/// Where the swap logs when the folder exists; otherwise it logs in the agent's state folder.
const LOG_DIR: &str = "/Library/Logs/Orbit";
const LOG_FILE: &str = "agent-install-swap.log";
/// System LaunchDaemons directory containing `<unit>.plist`.
const LAUNCH_DAEMONS_DIR: &str = "/Library/LaunchDaemons";
/// LaunchServices registration binary used (best-effort) to index `Orbit Agent.app` under `/opt`.
const LSREGISTER_PATH: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
const LSREGISTER_LIMIT: Duration = Duration::from_secs(15);
const PLUTIL_PATH: &str = "/usr/bin/plutil";
const MAX_PLIST_BYTES: u64 = 256 * 1024;
const PLIST_MODE: u32 = 0o644;
/// How long a booted-out job may take to leave launchd before the new one is bootstrapped.
const BOOTOUT_WAIT: Duration = Duration::from_secs(5);
const BOOTSTRAP_ATTEMPTS: usize = 5;
const BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_millis(200);

fn unit_override() -> Option<String> {
    std::env::var("ORBIT_AGENT_UNIT")
        .ok()
        .filter(|unit| valid_label(unit))
}

/// The active label may differ from the next install's default during a swap.
pub fn unit() -> String {
    active_unit(Path::new(LAUNCH_DAEMONS_DIR), unit_override())
}

fn active_unit(dir: &Path, explicit: Option<String>) -> String {
    if let Some(label) = explicit {
        return label;
    }
    let old = plist_path(dir, LEGACY_UNIT);
    let new = plist_path(dir, NEW_UNIT);
    let path = if new.exists()
        && (!old.exists() || print(NEW_UNIT).and_then(|s| s.pid) == Some(std::process::id()))
    {
        new
    } else {
        old
    };
    installed_label(&path).unwrap_or_else(|| DEFAULT_UNIT.into())
}

fn installed_label(path: &Path) -> Option<String> {
    let bytes = read_regular_plist(path).ok()?;
    let xml = plist_bytes_to_xml(path, &bytes).ok()?;
    Some(plist_label(&xml).ok()?.0)
}

/// Only a default installation can follow a change in the installer target.
pub(super) fn target_unit(active: &str) -> String {
    unit_override().unwrap_or_else(|| {
        if active == LEGACY_UNIT {
            DEFAULT_UNIT.into()
        } else {
            active.into()
        }
    })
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
    if std::env::var_os("ORBIT_AGENT_UNIT").is_some() && unit_override().is_none() {
        return Err(replace_error("invalid ORBIT_AGENT_UNIT"));
    }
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
    helper_busy(&SystemLaunchctl, &node.swap_unit)
        || (node.unit == NEW_UNIT && helper_busy(&SystemLaunchctl, LEGACY_HELPER))
}

/// macOS activates verified Developer ID binaries at the fixed `/opt/orbit-agent/live/bin/orbit-agent`
/// path while keeping `current -> live` stable for the LaunchDaemon plist.
pub(super) const ACTIVATION_MODE: runtime::ActivationMode = runtime::ActivationMode::FixedLive;

/// Requires a valid Apple Developer ID Application signature matching the Darwin Technician
/// signing policy on the unpacked binary before it is built into the runtime folder.
pub(super) fn verify_binary(binary: &Path) -> Result<(), ToolError> {
    super::macos_signature::verify_binary(binary)
}

/// Requires a valid Apple Developer ID Application signature, `Info.plist`, and `Orbit.icns`
/// matching the `Orbit Agent.app` signing policy before activation.
pub(super) fn verify_app_bundle(app_dir: &Path) -> Result<(), ToolError> {
    super::macos_signature::verify_app_bundle(app_dir)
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
    let program = runtime::version_executable(&plan.root, &plan.previous);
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
    // The one-shot job does not inherit the main daemon's environment.
    let environment = unit_override().map_or_else(String::new, |label| format!(
        "    <key>EnvironmentVariables</key><dict><key>ORBIT_AGENT_UNIT</key><string>{label}</string></dict>\n"
    ));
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
{environment}    <key>ProgramArguments</key>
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
    if swap_running(node) {
        abandon(
            node,
            plan,
            "tool.agent_update_busy",
            "install helper still active",
        );
        return false;
    }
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
    if SystemLaunchctl.unload(&node.swap_unit).is_err() {
        remove_plist(&plist);
        abandon(
            node,
            plan,
            "tool.agent_swap_start_failed",
            "could not unload finished install helper",
        );
        return false;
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
        control: Box::new(SystemLaunchctl),
        explicit: unit_override(),
        relabel: false,
        job: plan.unit.clone(),
        job_path: PathBuf::new(),
        state: plan.state.clone(),
        launch_daemons_dir: PathBuf::from(LAUNCH_DAEMONS_DIR),
        plist_backup: None,
        pending_reload: false,
    }
}

/// Before connecting to NATS, elect one daemon if a reboot loaded both
/// plists. Only an installer-staged successor may retire the legacy job.
pub fn before_connect(node: &Node) -> io::Result<()> {
    check_registration(&SystemLaunchctl, Path::new(LAUNCH_DAEMONS_DIR), &node.unit)
}

fn check_registration(control: &dyn Launchctl, dir: &Path, label: &str) -> io::Result<()> {
    if !matches!(label, LEGACY_UNIT | NEW_UNIT)
        || !plist_path(dir, LEGACY_UNIT).try_exists()?
        || !plist_path(dir, NEW_UNIT).try_exists()?
    {
        return Ok(());
    }
    if label != NEW_UNIT
        || !staged_relabel(dir)
        || control.service(label)?.and_then(|job| job.pid) != Some(std::process::id())
    {
        return Err(io::Error::other(
            "conflicting Orbit Agent launchd registration",
        ));
    }
    check_legacy_plist(dir)?;
    control.unload(LEGACY_UNIT)
}

fn check_legacy_plist(dir: &Path) -> io::Result<()> {
    if installed_label(&plist_path(dir, LEGACY_UNIT)).as_deref() != Some(LEGACY_UNIT) {
        return Err(io::Error::other(
            "previous LaunchDaemon label changed during migration",
        ));
    }
    Ok(())
}

/// Only a successor with incomplete cleanup needs a post-heartbeat check.
pub fn relabel_pending(state: &Path) -> bool {
    let dir = Path::new(LAUNCH_DAEMONS_DIR);
    plist_path(dir, NEW_UNIT).exists()
        && (plist_path(state, LEGACY_HELPER).exists() || staged_relabel(dir))
}

/// Called after successful presence publication. The swap owns the old
/// plist until it exits, including the entire readiness window.
pub fn finish_relabel(state: &Path) -> io::Result<()> {
    finish_relabel_on(&SystemLaunchctl, Path::new(LAUNCH_DAEMONS_DIR), state)
}

fn finish_relabel_on(control: &dyn Launchctl, dir: &Path, state: &Path) -> io::Result<()> {
    let helper = plist_path(state, LEGACY_HELPER);
    if !helper.try_exists()? && !staged_relabel(dir) {
        return Ok(());
    }
    if !plist_path(dir, NEW_UNIT).try_exists()?
        || helper_busy(control, LEGACY_HELPER)
        || control.service(NEW_UNIT)?.and_then(|job| job.pid) != Some(std::process::id())
        || control.service(LEGACY_UNIT)?.is_some()
    {
        return Ok(());
    }
    // A helper interrupted after bootstrap cannot commit its own swap.
    let old = plist_path(dir, LEGACY_UNIT);
    if staged_relabel(dir) {
        if old.try_exists()? {
            check_legacy_plist(dir)?;
            fs::remove_file(old)?;
        }
        fs::remove_file(dir.join(RELABEL_STAGE))?;
    } else if old.try_exists()? {
        return Ok(());
    }
    if helper.try_exists()? {
        control.unload(LEGACY_HELPER)?;
        fs::remove_file(helper)?;
    }
    Ok(())
}

/// A relabel runs under the old label. Its successor owns deferred cleanup.
pub(super) fn swap_ended(plan: &Plan) {
    if plan.unit == NEW_UNIT
        && print(LEGACY_HELPER).and_then(|job| job.pid) == Some(std::process::id())
    {
        return;
    }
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

    fn finished(&self) -> bool {
        self.pid.is_none() && matches!(self.state.as_deref(), Some("not running" | "exited"))
    }

    fn stopping(&self) -> bool {
        self.state.as_deref() == Some("SIGTERMed")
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

struct PlistBackup {
    path: PathBuf,
    original_bytes: Vec<u8>,
}

/// The real Mac: launchd and `proc_pidpath`.
pub struct LaunchdHost {
    control: Box<dyn Launchctl>,
    explicit: Option<String>,
    relabel: bool,
    job: String,
    job_path: PathBuf,
    state: PathBuf,
    launch_daemons_dir: PathBuf,
    plist_backup: Option<PlistBackup>,
    pending_reload: bool,
}

fn register_app_bundle(app_dir: &Path) {
    let mut command = BoundedCommand::new(LSREGISTER_PATH, LSREGISTER_LIMIT);
    command
        .arg("-f")
        .arg(app_dir)
        .discard_stdout()
        .discard_stderr();
    match command.run() {
        Ok(out) if out.success() => {
            tracing::info!(
                bundle = %app_dir.display(),
                "registered Orbit Agent.app with LaunchServices"
            );
        }
        Ok(out) => {
            tracing::warn!(
                bundle = %app_dir.display(),
                status = ?out.code(),
                "lsregister exited non-zero; continuing best-effort"
            );
        }
        Err(err) => {
            tracing::warn!(
                bundle = %app_dir.display(),
                %err,
                "lsregister could not run; continuing best-effort"
            );
        }
    }
}

fn read_regular_plist(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::other(format!(
            "{} must be a regular plist file, not a symlink",
            path.display()
        )));
    }
    if meta.len() > MAX_PLIST_BYTES {
        return Err(io::Error::other(format!(
            "{} exceeds maximum plist size ({MAX_PLIST_BYTES} bytes)",
            path.display()
        )));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_PLIST_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PLIST_BYTES {
        return Err(io::Error::other(format!(
            "{} exceeds maximum plist size ({MAX_PLIST_BYTES} bytes)",
            path.display()
        )));
    }
    Ok(bytes)
}

fn plist_bytes_to_xml(path: &Path, raw: &[u8]) -> Result<String, String> {
    if raw.starts_with(b"bplist") {
        let mut command = BoundedCommand::new(PLUTIL_PATH, super::COMMAND_LIMIT);
        command
            .args(["-convert", "xml1", "-o", "-"])
            .arg(path)
            .output_limit(MAX_PLIST_BYTES as usize)
            .on_overflow(Overflow::Kill);
        let out = command
            .run()
            .map_err(|err| format!("plutil could not convert {}: {err}", path.display()))?;
        if !out.success() {
            return Err(format!("plutil failed to convert {}", path.display()));
        }
        return Ok(out.stdout_lossy());
    }
    String::from_utf8(raw.to_vec())
        .map_err(|_| format!("{} is not valid UTF-8 XML plist", path.display()))
}

fn write_launchd_plist_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(io::Error::other(format!(
                "{} must be a regular plist file, not a symlink",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("plist path has no parent directory"))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::other("invalid plist filename"))?;
    let staged = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let write_res = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PLIST_MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&staged)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::set_permissions(&staged, fs::Permissions::from_mode(PLIST_MODE))?;
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        if unsafe { libc::geteuid() } == 0 {
            lchown(&staged, Some(0), Some(0))?;
        }
        fs::rename(&staged, path)?;
        #[cfg(test)]
        tests::PLIST_WRITES.set(tests::PLIST_WRITES.get() + 1);
        fs::File::open(parent)?.sync_all()
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&staged);
    }
    write_res
}

fn xml_unescape(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            return Err("malformed XML entity in LaunchDaemon plist".into());
        };
        match &after[..semi] {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            other => {
                return Err(format!(
                    "unsupported XML entity &{other}; in LaunchDaemon plist"
                ));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[derive(Debug)]
struct TopLevelEntry {
    key: String,
    val_tag: String,
    val_start: usize,
    val_end: usize,
}

fn plist_label(xml: &str) -> Result<(String, std::ops::Range<usize>), String> {
    let (entries, _) = parse_root_dict(xml)?;
    let mut labels = entries.iter().filter(|entry| entry.key == "Label");
    let entry = labels.next().ok_or("missing LaunchDaemon Label")?;
    let range = entry.val_start..entry.val_end;
    let label = xml[range.clone()]
        .strip_prefix("<string>")
        .and_then(|s| s.strip_suffix("</string>"))
        .ok_or("invalid LaunchDaemon Label")?;
    if labels.next().is_some() || !valid_label(label) {
        return Err("invalid or duplicate LaunchDaemon Label".into());
    }
    Ok((label.to_owned(), range))
}

/// Scans top-level `<key>...</key>` + value spans inside the root `<dict>` of an XML plist.
/// Returns `(entries, root_dict_close_offset)`.
fn parse_root_dict(xml: &str) -> Result<(Vec<TopLevelEntry>, usize), String> {
    let Some(plist_pos) = xml.find("<plist") else {
        return Err("LaunchDaemon plist missing <plist> root".into());
    };
    let Some(plist_gt) = xml[plist_pos..].find('>') else {
        return Err("LaunchDaemon plist has malformed <plist> tag".into());
    };
    let after_plist = plist_pos + plist_gt + 1;
    let Some(rel_dict) = xml[after_plist..].find("<dict>") else {
        return Err("LaunchDaemon plist missing top-level <dict>".into());
    };
    let mut pos = after_plist + rel_dict + "<dict>".len();
    let mut entries = Vec::new();

    while pos < xml.len() {
        let Some(rel_lt) = xml[pos..].find('<') else {
            break;
        };
        let tag_start = pos + rel_lt;
        if xml[tag_start..].starts_with("<!--") {
            let Some(end_c) = xml[tag_start + 4..].find("-->") else {
                return Err("unclosed XML comment in LaunchDaemon plist".into());
            };
            pos = tag_start + 4 + end_c + 3;
            continue;
        }
        let Some(rel_gt) = xml[tag_start..].find('>') else {
            return Err("unclosed XML tag in LaunchDaemon plist".into());
        };
        let tag_end = tag_start + rel_gt + 1;
        let tag_inner = xml[tag_start + 1..tag_end - 1].trim();
        if tag_inner == "/dict" {
            return Ok((entries, tag_start));
        }
        if tag_inner != "key" {
            return Err(format!(
                "expected <key> in LaunchDaemon plist root <dict>, found <{tag_inner}>"
            ));
        }
        let Some(rel_close_key) = xml[tag_end..].find("</key>") else {
            return Err("unclosed <key> in LaunchDaemon plist".into());
        };
        let key = xml_unescape(&xml[tag_end..tag_end + rel_close_key])?;
        let after_key = tag_end + rel_close_key + "</key>".len();
        let (val_tag, val_start, val_end) = scan_xml_element(xml, after_key)?;
        entries.push(TopLevelEntry {
            key,
            val_tag,
            val_start,
            val_end,
        });
        pos = val_end;
    }

    Err("unclosed root <dict> in LaunchDaemon plist".into())
}

/// Scans one complete XML element starting at or after `from`, returning `(tag_name, start, end)`.
fn scan_xml_element(xml: &str, mut pos: usize) -> Result<(String, usize, usize), String> {
    loop {
        let Some(rel_lt) = xml[pos..].find('<') else {
            return Err("unexpected end of LaunchDaemon plist waiting for value".into());
        };
        let start = pos + rel_lt;
        if xml[start..].starts_with("<!--") {
            let Some(end_c) = xml[start + 4..].find("-->") else {
                return Err("unclosed XML comment in LaunchDaemon plist".into());
            };
            pos = start + 4 + end_c + 3;
            continue;
        }
        let Some(rel_gt) = xml[start..].find('>') else {
            return Err("unclosed XML tag in LaunchDaemon plist".into());
        };
        let first_end = start + rel_gt + 1;
        let inner = xml[start + 1..first_end - 1].trim();
        let self_closing = inner.ends_with('/');
        let tag_name = inner
            .trim_end_matches('/')
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_owned();
        if tag_name.is_empty() || tag_name.starts_with('/') {
            return Err(format!("unexpected tag <{inner}> in LaunchDaemon plist"));
        }
        if self_closing {
            return Ok((tag_name, start, first_end));
        }
        let mut depth = 1usize;
        let mut cursor = first_end;
        while cursor < xml.len() {
            let Some(next_lt) = xml[cursor..].find('<') else {
                return Err(format!(
                    "unclosed <{tag_name}> element in LaunchDaemon plist"
                ));
            };
            let t_start = cursor + next_lt;
            if xml[t_start..].starts_with("<!--") {
                let Some(end_c) = xml[t_start + 4..].find("-->") else {
                    return Err("unclosed XML comment in LaunchDaemon plist".into());
                };
                cursor = t_start + 4 + end_c + 3;
                continue;
            }
            let Some(t_gt) = xml[t_start..].find('>') else {
                return Err("unclosed XML tag in LaunchDaemon plist".into());
            };
            let t_end = t_start + t_gt + 1;
            let t_inner = xml[t_start + 1..t_end - 1].trim();
            let t_self_closing = t_inner.ends_with('/');
            let t_is_closing = t_inner.starts_with('/');
            let t_name = t_inner
                .trim_start_matches('/')
                .trim_end_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("");
            if !t_self_closing && t_name == tag_name {
                if t_is_closing {
                    depth -= 1;
                    if depth == 0 {
                        return Ok((tag_name, start, t_end));
                    }
                } else {
                    depth += 1;
                }
            }
            cursor = t_end;
        }
        return Err(format!(
            "unclosed <{tag_name}> element in LaunchDaemon plist"
        ));
    }
}

/// Parses `<string>...</string>` elements inside an `<array>...</array>` slice, returning
/// `(unescaped_value, start_offset_in_xml, end_offset_in_xml)` for each item.
fn parse_string_array(
    xml: &str,
    arr_start: usize,
    arr_end: usize,
) -> Result<Vec<(String, usize, usize)>, String> {
    let slice = &xml[arr_start..arr_end];
    if slice.trim_end().ends_with("/>") {
        return Ok(Vec::new());
    }
    let Some(open_gt) = slice.find('>') else {
        return Err("malformed <array> in LaunchDaemon plist".into());
    };
    let mut pos = arr_start + open_gt + 1;
    let mut items = Vec::new();
    while pos < arr_end {
        let Some(rel_lt) = xml[pos..arr_end].find('<') else {
            break;
        };
        let t_start = pos + rel_lt;
        if xml[t_start..arr_end].starts_with("<!--") {
            let Some(end_c) = xml[t_start + 4..arr_end].find("-->") else {
                return Err("unclosed XML comment in <array>".into());
            };
            pos = t_start + 4 + end_c + 3;
            continue;
        }
        let Some(rel_gt) = xml[t_start..arr_end].find('>') else {
            return Err("unclosed XML tag in <array>".into());
        };
        let t_end = t_start + rel_gt + 1;
        let inner = xml[t_start + 1..t_end - 1].trim();
        if inner == "/array" {
            break;
        }
        if inner == "string" {
            let Some(rel_close) = xml[t_end..arr_end].find("</string>") else {
                return Err("unclosed <string> inside <array>".into());
            };
            let close_end = t_end + rel_close + "</string>".len();
            let val = xml_unescape(&xml[t_end..t_end + rel_close])?;
            items.push((val, t_start, close_end));
            pos = close_end;
        } else {
            let (_, _, elem_end) = scan_xml_element(xml, t_start)?;
            pos = elem_end;
        }
    }
    Ok(items)
}

/// Apply layout and scheduling changes together. Without Interactive, launchd
/// caps the WireGuard thread even when its user-interactive QoS request succeeds.
fn apply_launchd_edits(
    xml: &str,
    entries: &[TopLevelEntry],
    dict_close: usize,
    mut edits: Vec<(usize, usize, String)>,
) -> Result<Option<String>, String> {
    const INTERACTIVE: &str = "<string>Interactive</string>";
    let mut process_types = entries.iter().filter(|e| e.key == "ProcessType");
    if let Some(entry) = process_types.next() {
        if process_types.next().is_some() {
            return Err("duplicate LaunchDaemon ProcessType".into());
        }
        if &xml[entry.val_start..entry.val_end] != INTERACTIVE {
            edits.push((entry.val_start, entry.val_end, INTERACTIVE.into()));
        }
    } else {
        edits.push((
            dict_close,
            dict_close,
            format!("    <key>ProcessType</key>\n    {INTERACTIVE}\n"),
        ));
    }

    if edits.is_empty() {
        return Ok(None);
    }

    // Apply edits from end to start so byte offsets remain valid.
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.0));
    let mut updated = xml.to_owned();
    for (start, end, replacement) in edits {
        updated.replace_range(start..end, &replacement);
    }

    Ok(Some(updated))
}

/// Reconciles an existing LaunchDaemon XML plist for an `Orbit Agent.app` activation.
///
/// Ensures:
/// 1. `ProgramArguments[0]` equals `expected_program` (preserving any trailing arguments).
/// 2. `AssociatedBundleIdentifiers` contains `dev.hardimpact.orbit-agent`.
/// 3. `ProcessType` is `Interactive`.
/// 4. All other keys (`EnvironmentVariables`, `StandardOutPath`, `StandardErrorPath`,
///    `KeepAlive`, `RunAtLoad`, `Label`, etc.) are preserved verbatim.
///
/// Returns `Ok(None)` when the plist is already converged (idempotent no-op), or `Ok(Some(xml))`
/// with the updated XML plist when changes are needed.
pub(crate) fn reconcile_launchd_plist(
    xml: &str,
    expected_program: &str,
) -> Result<Option<String>, String> {
    let (entries, dict_close) = parse_root_dict(xml)?;
    let mut edits: Vec<(usize, usize, String)> = Vec::new();

    // 1. Reconcile ProgramArguments[0].
    let Some(prog_entry) = entries.iter().find(|e| e.key == "ProgramArguments") else {
        return Err("LaunchDaemon plist is missing ProgramArguments".into());
    };
    if prog_entry.val_tag != "array" {
        return Err("LaunchDaemon plist ProgramArguments is not an <array>".into());
    }
    let prog_args = parse_string_array(xml, prog_entry.val_start, prog_entry.val_end)?;
    let Some((first_arg, first_start, first_end)) = prog_args.first() else {
        return Err("LaunchDaemon plist ProgramArguments array is empty".into());
    };
    if first_arg != expected_program {
        edits.push((
            *first_start,
            *first_end,
            format!("<string>{}</string>", xml_escape(expected_program)),
        ));
    }

    // 2. Reconcile AssociatedBundleIdentifiers.
    match entries
        .iter()
        .find(|e| e.key == "AssociatedBundleIdentifiers")
    {
        Some(assoc) if assoc.val_tag == "array" => {
            let existing = parse_string_array(xml, assoc.val_start, assoc.val_end)?;
            if !existing
                .iter()
                .any(|(val, _, _)| val == ASSOCIATED_BUNDLE_ID)
            {
                let mut rebuilt = String::from("<array>\n        <string>");
                rebuilt.push_str(&xml_escape(ASSOCIATED_BUNDLE_ID));
                rebuilt.push_str("</string>\n");
                for (val, _, _) in existing {
                    rebuilt.push_str("        <string>");
                    rebuilt.push_str(&xml_escape(&val));
                    rebuilt.push_str("</string>\n");
                }
                rebuilt.push_str("    </array>");
                edits.push((assoc.val_start, assoc.val_end, rebuilt));
            }
        }
        Some(assoc) if assoc.val_tag == "string" => {
            let slice = &xml[assoc.val_start..assoc.val_end];
            let existing_val = slice
                .strip_prefix("<string>")
                .and_then(|s| s.strip_suffix("</string>"))
                .ok_or_else(|| "malformed AssociatedBundleIdentifiers <string>".to_owned())
                .and_then(xml_unescape)?;
            if existing_val != ASSOCIATED_BUNDLE_ID {
                let rebuilt = format!(
                    "<array>\n        <string>{}</string>\n        <string>{}</string>\n    </array>",
                    xml_escape(ASSOCIATED_BUNDLE_ID),
                    xml_escape(&existing_val),
                );
                edits.push((assoc.val_start, assoc.val_end, rebuilt));
            }
        }
        Some(_) => {
            return Err(
                "LaunchDaemon plist AssociatedBundleIdentifiers has unexpected type".into(),
            );
        }
        None => {
            let insertion = format!(
                "    <key>AssociatedBundleIdentifiers</key>\n    <array>\n        <string>{}</string>\n    </array>\n",
                xml_escape(ASSOCIATED_BUNDLE_ID),
            );
            edits.push((dict_close, dict_close, insertion));
        }
    }

    let Some(updated) = apply_launchd_edits(xml, &entries, dict_close, edits)? else {
        return Ok(None);
    };

    // Self-consistency check: reconciled output must parse cleanly and require zero further edits.
    if reconcile_launchd_plist_converged(&updated, expected_program)? {
        Ok(Some(updated))
    } else {
        Err("reconciled LaunchDaemon plist failed self-consistency check".into())
    }
}

fn reconcile_launchd_plist_converged(xml: &str, expected_program: &str) -> Result<bool, String> {
    let (entries, _) = parse_root_dict(xml)?;
    let Some(prog) = entries.iter().find(|e| e.key == "ProgramArguments") else {
        return Ok(false);
    };
    let args = parse_string_array(xml, prog.val_start, prog.val_end)?;
    if args.first().map(|(s, _, _)| s.as_str()) != Some(expected_program) {
        return Ok(false);
    }
    let Some(assoc) = entries
        .iter()
        .find(|e| e.key == "AssociatedBundleIdentifiers")
    else {
        return Ok(false);
    };
    if assoc.val_tag == "array" {
        let ids = parse_string_array(xml, assoc.val_start, assoc.val_end)?;
        Ok(ids.iter().any(|(s, _, _)| s == ASSOCIATED_BUNDLE_ID))
    } else if assoc.val_tag == "string" {
        let slice = &xml[assoc.val_start..assoc.val_end];
        let val = slice
            .strip_prefix("<string>")
            .and_then(|s| s.strip_suffix("</string>"))
            .ok_or_else(|| "malformed AssociatedBundleIdentifiers <string>".to_owned())
            .and_then(xml_unescape)?;
        Ok(val == ASSOCIATED_BUNDLE_ID)
    } else {
        Ok(false)
    }
}

/// Reconciles an existing LaunchDaemon XML plist when downgrading/activating a legacy bare
/// `bin/orbit-agent` build.
///
/// Ensure Interactive scheduling, preserving the existing program unless
/// switching back from the app bundle. Keep trailing arguments verbatim.
pub(crate) fn reconcile_launchd_plist_for_bare(
    xml: &str,
    bundle_current_program: &str,
    bundle_live_program: &str,
    bare_program: &str,
) -> Result<Option<String>, String> {
    let (entries, dict_close) = parse_root_dict(xml)?;
    let Some(prog_entry) = entries.iter().find(|e| e.key == "ProgramArguments") else {
        return Err("LaunchDaemon plist is missing ProgramArguments".into());
    };
    if prog_entry.val_tag != "array" {
        return Err("LaunchDaemon plist ProgramArguments is not an <array>".into());
    }
    let prog_args = parse_string_array(xml, prog_entry.val_start, prog_entry.val_end)?;
    let Some((first_arg, first_start, first_end)) = prog_args.first() else {
        return Err("LaunchDaemon plist ProgramArguments array is empty".into());
    };
    let mut edits = Vec::new();
    let expected = if first_arg == bundle_current_program || first_arg == bundle_live_program {
        edits.push((
            *first_start,
            *first_end,
            format!("<string>{}</string>", xml_escape(bare_program)),
        ));
        bare_program
    } else {
        first_arg.as_str()
    };
    let Some(updated) = apply_launchd_edits(xml, &entries, dict_close, edits)? else {
        return Ok(None);
    };
    let (recheck_entries, _) = parse_root_dict(&updated)?;
    let Some(recheck_prog) = recheck_entries.iter().find(|e| e.key == "ProgramArguments") else {
        return Err("reconciled bare LaunchDaemon plist failed self-consistency check".into());
    };
    let recheck_args = parse_string_array(&updated, recheck_prog.val_start, recheck_prog.val_end)?;
    if recheck_args.first().map(|(s, _, _)| s.as_str()) == Some(expected) {
        Ok(Some(updated))
    } else {
        Err("reconciled bare LaunchDaemon plist failed self-consistency check".into())
    }
}

trait Launchctl {
    fn service(&self, label: &str) -> io::Result<Option<Service>>;
    fn unload(&self, label: &str) -> io::Result<()>;
    fn bootstrap(&self, path: &Path) -> bool;
    fn kickstart(&self, label: &str) -> bool;
}

struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn kickstart(&self, label: &str) -> bool {
        quiet(
            "launchctl",
            &["kickstart", "-k", &format!("system/{label}")],
        )
    }

    fn service(&self, label: &str) -> io::Result<Option<Service>> {
        let mut command = BoundedCommand::new("/bin/launchctl", super::COMMAND_LIMIT);
        command
            .args(["print", &format!("system/{label}")])
            .discard_stderr()
            .stdout_limit(64 * 1024)
            .on_overflow(Overflow::Kill);
        let out = command
            .run()
            .map_err(|_| io::Error::other("launchctl print failed"))?;
        match out.code() {
            Some(0) => Ok(Some(parse_print(&out.stdout_lossy()))),
            // launchctl's "Could not find service" in the system domain.
            Some(113) => Ok(None),
            _ => Err(io::Error::other("cannot determine launchd job state")),
        }
    }

    fn unload(&self, label: &str) -> io::Result<()> {
        let Some(job) = self.service(label)? else {
            return Ok(());
        };
        if job.pid == Some(std::process::id()) || (label == LEGACY_HELPER && !job.finished()) {
            return Err(io::Error::other(
                "refusing to unload an active install helper",
            ));
        }
        quiet("launchctl", &["bootout", &format!("system/{label}")]);
        let deadline = Instant::now() + BOOTOUT_WAIT;
        while self.service(label)?.is_some() {
            if Instant::now() >= deadline {
                return Err(io::Error::other("launchd did not retire the previous job"));
            }
            std::thread::sleep(BOOTSTRAP_RETRY_DELAY);
        }
        Ok(())
    }

    fn bootstrap(&self, path: &Path) -> bool {
        let Some(path) = path.to_str() else {
            return false;
        };
        for attempt in 0..BOOTSTRAP_ATTEMPTS {
            if quiet("launchctl", &["bootstrap", "system", path]) {
                return true;
            }
            if attempt + 1 < BOOTSTRAP_ATTEMPTS {
                std::thread::sleep(BOOTSTRAP_RETRY_DELAY);
            }
        }
        false
    }
}

fn helper_busy(control: &dyn Launchctl, label: &str) -> bool {
    match control.service(label) {
        Ok(None) => false,
        Ok(Some(job)) => !job.finished(),
        Err(_) => true,
    }
}

fn staged_relabel(dir: &Path) -> bool {
    let Ok(stage) = fs::symlink_metadata(dir.join(RELABEL_STAGE)) else {
        return false;
    };
    stage.is_file()
        && fs::symlink_metadata(plist_path(dir, NEW_UNIT))
            .is_ok_and(|new| new.is_file() && (stage.dev(), stage.ino()) == (new.dev(), new.ino()))
}

fn replace_error(err: impl std::fmt::Display) -> ToolError {
    ToolError::new("tool.agent_replace_failed", err.to_string())
}

fn rollback_error(err: impl std::fmt::Display) -> ToolError {
    ToolError::new("tool.agent_rollback_failed", err.to_string())
}

impl LaunchdHost {
    /// Reconciles the LaunchDaemon plist inside `self.launch_daemons_dir` for `root`/`unit`
    /// without invoking `lsregister` (shared between production and unit tests).
    fn reconcile_plist_file(
        &mut self,
        root: &Path,
        unit: &str,
        is_app_bundle: bool,
    ) -> Result<bool, ToolError> {
        let unit = self.explicit.as_deref().unwrap_or(unit);
        if !valid_label(unit) {
            return Err(replace_error("invalid LaunchDaemon label"));
        }
        self.job = unit.to_owned();
        let dir = &self.launch_daemons_dir;
        let old = plist_path(dir, LEGACY_UNIT);
        let new = plist_path(dir, NEW_UNIT);
        let migrate = unit == NEW_UNIT
            && self.explicit.is_none()
            && old.try_exists().map_err(replace_error)?;
        let resume = migrate && staged_relabel(dir);
        if matches!(unit, LEGACY_UNIT | NEW_UNIT)
            && old.try_exists().map_err(replace_error)?
            && new.try_exists().map_err(replace_error)?
            && !resume
        {
            return Err(replace_error("conflicting Orbit Agent LaunchDaemon plists"));
        }
        let mut plist_file = if migrate { old } else { plist_path(dir, unit) };
        // A custom Label can live in a default-named file.
        if !matches!(unit, LEGACY_UNIT | NEW_UNIT)
            && !plist_file.try_exists().map_err(replace_error)?
        {
            for name in [LEGACY_UNIT, NEW_UNIT] {
                let path = plist_path(dir, name);
                if installed_label(&path).as_deref() == Some(unit) {
                    plist_file = path;
                    break;
                }
            }
        }
        self.job_path = plist_file.clone();
        let original_bytes = match read_regular_plist(&plist_file) {
            Ok(bytes) => bytes,
            Err(err) if !is_app_bundle && err.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(err) => {
                return Err(ToolError::new(
                    "tool.agent_replace_failed",
                    format!("read LaunchDaemon plist {}: {err}", plist_file.display()),
                ));
            }
        };
        let xml = plist_bytes_to_xml(&plist_file, &original_bytes).map_err(|err| {
            ToolError::new(
                "tool.agent_replace_failed",
                format!("parse LaunchDaemon plist: {err}"),
            )
        })?;
        let (installed, _) =
            plist_label(&xml).map_err(|_| replace_error("invalid LaunchDaemon plist or Label"))?;
        let migrate = migrate && installed == LEGACY_UNIT;
        if !migrate && installed != unit {
            if self.explicit.is_some() || matches!(installed.as_str(), LEGACY_UNIT | NEW_UNIT) {
                return Err(replace_error(
                    "LaunchDaemon label does not match the requested unit",
                ));
            }
            self.job = installed;
        }
        let bundle_current = root.join(runtime::CURRENT).join(runtime::APP_BUNDLE_AGENT);
        let bundle_current_str = bundle_current.to_str().ok_or_else(|| {
            ToolError::new(
                "tool.agent_replace_failed",
                "expected app bundle path is not valid UTF-8",
            )
        })?;
        let updated_xml = if is_app_bundle {
            reconcile_launchd_plist(&xml, bundle_current_str)
        } else {
            let bundle_live = runtime::live_app_bundle_agent(root);
            let bundle_live_str = bundle_live.to_str().ok_or_else(|| {
                ToolError::new(
                    "tool.agent_replace_failed",
                    "expected live app bundle path is not valid UTF-8",
                )
            })?;
            let bare_current = root.join(runtime::CURRENT).join(runtime::AGENT);
            let bare_current_str = bare_current.to_str().ok_or_else(|| {
                ToolError::new(
                    "tool.agent_replace_failed",
                    "expected bare binary path is not valid UTF-8",
                )
            })?;
            reconcile_launchd_plist_for_bare(
                &xml,
                bundle_current_str,
                bundle_live_str,
                bare_current_str,
            )
        }
        .map_err(|_| replace_error("cannot reconcile LaunchDaemon plist"))?;
        if migrate {
            let mut candidate = updated_xml.unwrap_or(xml);
            let (_, span) = plist_label(&candidate)
                .map_err(|_| replace_error("invalid staged LaunchDaemon Label"))?;
            candidate.replace_range(span, &format!("<string>{NEW_UNIT}</string>"));
            if resume {
                if read_regular_plist(&new).map_err(replace_error)? != candidate.as_bytes() {
                    return Err(replace_error("staged LaunchDaemon does not match the swap"));
                }
            } else {
                if self
                    .control
                    .service(NEW_UNIT)
                    .map_err(replace_error)?
                    .is_some()
                {
                    return Err(replace_error("target LaunchDaemon is already loaded"));
                }
                let stage = dir.join(RELABEL_STAGE);
                write_launchd_plist_atomic(&stage, candidate.as_bytes()).map_err(replace_error)?;
                // Publish without clobbering a competing installation.
                fs::hard_link(stage, &new).map_err(replace_error)?;
            }
            self.job_path = new;
            self.relabel = true;
            self.pending_reload = true;
            return Ok(true);
        }
        let Some(updated_xml) = updated_xml else {
            return Ok(false);
        };
        write_launchd_plist_atomic(&plist_file, updated_xml.as_bytes()).map_err(|err| {
            ToolError::new(
                "tool.agent_replace_failed",
                format!("write LaunchDaemon plist {}: {err}", plist_file.display()),
            )
        })?;
        self.plist_backup = Some(PlistBackup {
            path: plist_file,
            original_bytes,
        });
        self.pending_reload = true;
        Ok(true)
    }

    /// Restores the pre-swap LaunchDaemon plist backup if reconciliation modified it.
    fn restore_plist_backup(&mut self) -> Result<bool, ToolError> {
        let Some(backup) = self.plist_backup.take() else {
            return Ok(false);
        };
        write_launchd_plist_atomic(&backup.path, &backup.original_bytes).map_err(|err| {
            ToolError::new(
                "tool.agent_rollback_failed",
                format!(
                    "restore LaunchDaemon plist {}: {err}",
                    backup.path.display()
                ),
            )
        })?;
        self.pending_reload = true;
        Ok(true)
    }
}

impl Host for LaunchdHost {
    fn restart(&mut self, _unit: &str) -> bool {
        if self.pending_reload {
            self.pending_reload = false;
            // A replay can find either job registered. Establish absence before
            // bootstrap, including when a failed bootstrap partially loaded it.
            if self.relabel && self.control.unload(LEGACY_UNIT).is_err() {
                return false;
            }
            return self.control.unload(&self.job).is_ok()
                && self.control.bootstrap(&self.job_path);
        }
        self.control.kickstart(&self.job)
    }

    fn main_pid(&mut self, _unit: &str) -> Option<u32> {
        self.control.service(&self.job).ok()??.pid
    }

    fn active(&mut self, _unit: &str) -> bool {
        self.control
            .service(&self.job)
            .is_ok_and(|job| job.is_some_and(|s| s.running()))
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

    fn verify_fixed_app_bundle(&mut self, app_dir: &Path) -> Result<(), ToolError> {
        verify_app_bundle(app_dir)
    }

    fn prepare_launch_environment(&mut self, root: &Path, unit: &str) -> Result<(), ToolError> {
        let has_bundle = runtime::live_has_app_bundle(root);
        if has_bundle {
            register_app_bundle(&runtime::live_app_bundle(root));
        }
        let changed = self.reconcile_plist_file(root, unit, has_bundle)?;
        if changed {
            if self.relabel {
                tracing::info!(unit, "staged replacement LaunchDaemon label");
            } else {
                tracing::info!(
                    unit,
                    "updated Technician LaunchDaemon plist, reloading via bootout and bootstrap"
                );
            }
        }
        Ok(())
    }

    fn commit_launch_environment(&mut self) -> Result<(), ToolError> {
        if self.relabel {
            if !staged_relabel(&self.launch_daemons_dir) {
                return Err(replace_error(
                    "staged LaunchDaemon changed during migration",
                ));
            }
            check_legacy_plist(&self.launch_daemons_dir).map_err(replace_error)?;
            fs::remove_file(plist_path(&self.launch_daemons_dir, LEGACY_UNIT))
                .map_err(replace_error)?;
            remove_plist(&self.launch_daemons_dir.join(RELABEL_STAGE));
            self.relabel = false;
        }
        Ok(())
    }

    fn rollback_launch_environment(&mut self, unit: &str) -> Result<(), ToolError> {
        if self.relabel {
            if !staged_relabel(&self.launch_daemons_dir) {
                return Err(rollback_error(
                    "staged LaunchDaemon changed during migration",
                ));
            }
            self.control.unload(NEW_UNIT).map_err(rollback_error)?;
            fs::remove_file(&self.job_path).map_err(rollback_error)?;
            remove_plist(&self.launch_daemons_dir.join(RELABEL_STAGE));
            self.job = LEGACY_UNIT.into();
            self.job_path = plist_path(&self.launch_daemons_dir, LEGACY_UNIT);
            self.relabel = false;
            self.pending_reload = true;
        }
        if self.restore_plist_backup()? {
            tracing::warn!(
                unit,
                "restored pre-swap LaunchDaemon plist backup; will reload via bootout + bootstrap"
            );
        }
        Ok(())
    }

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// One proxy job per host, independent of the agent's swap job and process group.
pub const PROXY_UNIT: &str = "dev.hardimpact.orbit-proxy";
/// Allow the full 15-minute HTTP drain before launchd enforces termination.
const PROXY_EXIT_TIMEOUT: Duration = Duration::from_secs(910);
/// Include time for launchd to release the label after the process exits.
pub const PROXY_DRAIN_WAIT: Duration = PROXY_EXIT_TIMEOUT.saturating_add(BOOTOUT_WAIT);

/// A successful bootout may leave the old job registered while transfers drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyInstall {
    Draining,
    Installed,
}

/// The installed plist also records which contents occupied the fixed executable
/// path at bootstrap. A normal agent restart leaves a matching job alone.
#[derive(Debug)]
pub struct ProxyJob {
    path: PathBuf,
    plist: String,
}

impl ProxyJob {
    /// Only the managed agent may create a system daemon.
    pub fn new(state: &Path) -> io::Result<Self> {
        ready(&node(state)).map_err(|e| io::Error::other(e.detail))?;
        Ok(Self {
            path: Path::new(LAUNCH_DAEMONS_DIR).join(format!("{PROXY_UNIT}.plist")),
            plist: Self::definition(state)?,
        })
    }

    /// The exact launchd configuration for this agent and state directory.
    pub fn definition(state: &Path) -> io::Result<String> {
        let binary = own_exe()?;
        let digest = runtime::sha256_file(&binary)?;
        Self::render(state, &binary, &digest)
    }

    fn render(state: &Path, binary: &Path, digest: &str) -> io::Result<String> {
        let path = |p: &Path| {
            p.to_str()
                .filter(|_| p.is_absolute())
                .map(xml_escape)
                .ok_or_else(|| io::Error::other("expected an absolute launchd path"))
        };
        let log = path(&state.join("proxy.log"))?;
        let binary = path(binary)?;
        let state = path(state)?;
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{PROXY_UNIT}</string>
  <!-- executable sha256 {digest} -->
  <key>ProgramArguments</key><array>
    <string>{binary}</string><string>proxy</string>
    <string>--state-dir</string><string>{state}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ExitTimeOut</key><integer>{exit_timeout}</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict></plist>
"#,
            exit_timeout = PROXY_EXIT_TIMEOUT.as_secs(),
        );
        Ok(plist)
    }

    fn matches(&self) -> io::Result<bool> {
        match read_regular_plist(&self.path) {
            Ok(bytes) => Ok(bytes == self.plist.as_bytes()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the persistent job definition is still present.
    pub fn installed(&self) -> bool {
        self.path.is_file()
    }

    /// The PID that must answer the bridge probe. A missing plist counts as removal.
    pub fn pid(&self) -> Option<u32> {
        if !self.installed() {
            return None;
        }
        print(PROXY_UNIT)?.pid
    }

    /// A previous agent may already have requested bootout before restarting.
    pub fn current(&self) -> io::Result<bool> {
        Ok(self.matches()? && SystemProxy.service().is_some_and(|job| !job.stopping()))
    }

    /// Begin an installation. While draining, call `finish_install` to recheck
    /// the label without issuing a second bootout.
    pub fn install(&self) -> io::Result<ProxyInstall> {
        self.install_on(&SystemProxy)
    }

    /// Bootstrap only when launchd has released the previous registration.
    pub fn finish_install(&self) -> io::Result<ProxyInstall> {
        self.finish_on(&SystemProxy)
    }

    /// Boot out the job and forget its plist.
    pub fn remove(&self) -> io::Result<()> {
        self.remove_on(&SystemProxy)
    }

    fn install_on(&self, host: &impl ProxyHost) -> io::Result<ProxyInstall> {
        if let Some(job) = host.service() {
            if job.stopping() {
                return Ok(ProxyInstall::Draining);
            }
            if self.matches()? {
                return Ok(ProxyInstall::Installed);
            }
            host.bootout()?;
        }
        self.finish_on(host)
    }

    fn finish_on(&self, host: &impl ProxyHost) -> io::Result<ProxyInstall> {
        if host.service().is_some() {
            return Ok(ProxyInstall::Draining);
        }
        write_launchd_plist_atomic(&self.path, self.plist.as_bytes())?;
        host.bootstrap(&self.path)?;
        Ok(ProxyInstall::Installed)
    }

    fn remove_on(&self, host: &impl ProxyHost) -> io::Result<()> {
        if host.service().is_some_and(|job| !job.stopping()) {
            host.bootout()?;
        }
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

trait ProxyHost {
    fn service(&self) -> Option<Service>;
    fn bootout(&self) -> io::Result<()>;
    fn bootstrap(&self, path: &Path) -> io::Result<()>;
}

struct SystemProxy;

impl ProxyHost for SystemProxy {
    fn service(&self) -> Option<Service> {
        print(PROXY_UNIT)
    }

    fn bootout(&self) -> io::Result<()> {
        if !quiet("launchctl", &["bootout", &format!("system/{PROXY_UNIT}")]) {
            return Err(io::Error::other("bootout Orbit Proxy"));
        }
        Ok(())
    }

    fn bootstrap(&self, path: &Path) -> io::Result<()> {
        let path = path
            .to_str()
            .ok_or_else(|| io::Error::other("invalid proxy plist path"))?;
        for _ in 0..BOOTSTRAP_ATTEMPTS {
            if quiet("launchctl", &["bootstrap", "system", path]) {
                return Ok(());
            }
            std::thread::sleep(BOOTSTRAP_RETRY_DELAY);
        }
        Err(io::Error::other("bootstrap Orbit Proxy"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn proxy_job_plist_install_update_remove() {
        use std::cell::Cell;

        #[derive(Default)]
        struct Fake {
            starts: Cell<usize>,
            stops: Cell<usize>,
            draining: Cell<bool>,
        }
        impl ProxyHost for Fake {
            fn service(&self) -> Option<Service> {
                if self.draining.get() {
                    Some(parse_print("\tstate = SIGTERMed"))
                } else if self.starts.get() > self.stops.get() {
                    Some(parse_print(RUNNING))
                } else {
                    None
                }
            }
            fn bootout(&self) -> io::Result<()> {
                assert!(
                    !self.draining.replace(true),
                    "bootout repeated during drain"
                );
                self.stops.set(self.stops.get() + 1);
                Ok(())
            }
            fn bootstrap(&self, path: &Path) -> io::Result<()> {
                assert!(
                    self.service().is_none(),
                    "bootstrap while launchd still holds the label"
                );
                assert!(
                    Command::new(PLUTIL_PATH)
                        .arg("-lint")
                        .arg(path)
                        .output()?
                        .status
                        .success()
                );
                self.starts.set(self.starts.get() + 1);
                Ok(())
            }
        }
        let host = Fake::default();
        let dir = std::env::temp_dir().join(Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let job = |sha| ProxyJob {
            path: dir.join(format!("{PROXY_UNIT}.plist")),
            plist: ProxyJob::render(
                Path::new("/private/Orbit & state"),
                Path::new("/opt/orbit-agent/live/bin/orbit-agent"),
                sha,
            )
            .unwrap(),
        };
        let first = job("abc");
        assert_eq!(first.install_on(&host).unwrap(), ProxyInstall::Installed);
        assert_eq!(first.install_on(&host).unwrap(), ProxyInstall::Installed);
        assert_eq!((host.starts.get(), host.stops.get()), (1, 0));
        let next = job("def");
        assert_eq!(next.install_on(&host).unwrap(), ProxyInstall::Draining);
        // An agent restart while launchd still reports SIGTERMed must also wait.
        assert_eq!(next.install_on(&host).unwrap(), ProxyInstall::Draining);
        for _ in 0..45 {
            assert_eq!(next.finish_on(&host).unwrap(), ProxyInstall::Draining);
        }
        assert!(first.matches().unwrap());
        assert_eq!((host.starts.get(), host.stops.get()), (1, 1));
        host.draining.set(false);
        assert_eq!(next.finish_on(&host).unwrap(), ProxyInstall::Installed);
        assert_eq!(next.install_on(&host).unwrap(), ProxyInstall::Installed);
        assert_eq!((host.starts.get(), host.stops.get()), (2, 1));
        assert!(next.matches().unwrap());
        assert!(next.plist.contains("/private/Orbit &amp; state"));
        assert!(next.plist.contains("<string>proxy</string>"));
        assert!(!next.plist.contains("EnvironmentVariables"));
        next.remove_on(&host).unwrap();
        next.remove_on(&host).unwrap();
        assert!(!next.path.exists());
        assert_eq!(host.stops.get(), 2);
        fs::remove_dir(dir).unwrap();
    }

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
                "<key>AssociatedBundleIdentifiers</key>\n    <array>\n        <string>dev.hardimpact.orbit-agent</string>\n    </array>"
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

    const LEGACY_LAUNCHDAEMON_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dev.hardimpact.orbit-agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>/opt/orbit-agent/current/bin/orbit-agent</string>
        <string>--state-dir</string>
        <string>/Library/Application Support/Orbit/agent</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>ORBIT_STATE_DIR</key>
        <string>/Library/Application Support/Orbit/agent</string>
        <key>ORBIT_NODE</key>
        <string>mini</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/Library/Logs/Orbit/agent.log</string>
    <key>StandardErrorPath</key>
    <string>/Library/Logs/Orbit/agent.err.log</string>
</dict>
</plist>
"#;

    thread_local! {
        pub(super) static PLIST_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    const INTERACTIVE: &str = "    <key>ProcessType</key>\n    <string>Interactive</string>\n";

    fn with_interactive(xml: &str) -> String {
        xml.replace(
            "</dict>\n</plist>",
            &format!("{INTERACTIVE}</dict>\n</plist>"),
        )
    }

    #[derive(Default, Clone)]
    struct FakeLaunchctl(std::rc::Rc<std::cell::RefCell<FakeJobs>>);

    #[derive(Default)]
    struct FakeJobs {
        loaded: std::collections::BTreeSet<String>,
        calls: Vec<String>,
        fail_next_bootstrap: bool,
        helper_exited: bool,
    }

    impl Launchctl for FakeLaunchctl {
        fn kickstart(&self, label: &str) -> bool {
            let mut jobs = self.0.borrow_mut();
            jobs.calls.push(format!("kickstart -k {label}"));
            jobs.loaded.contains(label)
        }

        fn service(&self, label: &str) -> io::Result<Option<Service>> {
            let jobs = self.0.borrow();
            let stopped = label == LEGACY_HELPER && jobs.helper_exited;
            Ok(jobs.loaded.contains(label).then(|| Service {
                state: Some(if stopped { "not running" } else { "running" }.into()),
                pid: (!stopped).then(std::process::id),
            }))
        }

        fn unload(&self, label: &str) -> io::Result<()> {
            let mut jobs = self.0.borrow_mut();
            assert!(
                label != LEGACY_HELPER || jobs.helper_exited,
                "running helper booted itself out"
            );
            if jobs.loaded.remove(label) {
                jobs.calls.push(format!("bootout {label}"));
            }
            Ok(())
        }

        fn bootstrap(&self, path: &Path) -> bool {
            let dir = path.parent().unwrap();
            let (label, _) = plist_label(&fs::read_to_string(path).unwrap()).unwrap();
            let mut jobs = self.0.borrow_mut();
            assert!(!jobs.loaded.contains(LEGACY_UNIT) && !jobs.loaded.contains(NEW_UNIT));
            assert!(
                plist_path(dir, LEGACY_UNIT).is_file(),
                "old plist removed before readiness"
            );
            assert_eq!(plist_path(dir, NEW_UNIT).is_file(), label == NEW_UNIT);
            jobs.calls.push(format!("bootstrap {label}"));
            jobs.loaded.insert(label);
            // Even a failed command can leave a registration behind.
            !std::mem::take(&mut jobs.fail_next_bootstrap)
        }
    }

    struct SwapFixture {
        dir: PathBuf,
        control: FakeLaunchctl,
    }

    impl SwapFixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("orbit-relabel-{}", Uuid::new_v4()));
            fs::create_dir_all(dir.join("state")).unwrap();
            fs::write(plist_path(&dir, LEGACY_UNIT), LEGACY_LAUNCHDAEMON_PLIST).unwrap();
            fs::write(plist_path(&dir.join("state"), LEGACY_HELPER), "helper").unwrap();
            let control = FakeLaunchctl::default();
            control
                .0
                .borrow_mut()
                .loaded
                .extend([LEGACY_UNIT.into(), LEGACY_HELPER.into()]);
            Self { dir, control }
        }

        fn host(&self) -> LaunchdHost {
            LaunchdHost {
                control: Box::new(self.control.clone()),
                explicit: None,
                relabel: false,
                job: NEW_UNIT.into(),
                job_path: PathBuf::new(),
                state: self.dir.join("state"),
                launch_daemons_dir: self.dir.clone(),
                plist_backup: None,
                pending_reload: false,
            }
        }
    }

    impl Drop for SwapFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn process_type_and_relabel_share_one_write_and_reload() {
        let f = SwapFixture::new();
        let mut host = f.host();
        PLIST_WRITES.set(0);
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), NEW_UNIT, false)
                .unwrap()
        );
        assert!(staged_relabel(&f.dir));
        assert_eq!(
            fs::read_to_string(&host.job_path).unwrap(),
            with_interactive(LEGACY_LAUNCHDAEMON_PLIST).replace(LEGACY_UNIT, NEW_UNIT)
        );
        assert_eq!(
            fs::read_to_string(plist_path(&f.dir, LEGACY_UNIT)).unwrap(),
            LEGACY_LAUNCHDAEMON_PLIST
        );
        assert!(host.restart(NEW_UNIT));
        host.commit_launch_environment().unwrap();
        finish_relabel_on(&f.control, &f.dir, &host.state).unwrap();
        assert_eq!(PLIST_WRITES.get(), 1);
        let jobs = f.control.0.borrow();
        assert_eq!(
            jobs.calls,
            [
                format!("bootout {LEGACY_UNIT}"),
                format!("bootstrap {NEW_UNIT}")
            ]
        );
        assert!(jobs.loaded.contains(LEGACY_HELPER));
    }

    fn assert_only_process_type_added(bundle: bool) {
        let f = SwapFixture::new();
        let mut host = f.host();
        let custom = "dev.example.technician";
        host.explicit = Some(custom.into());
        let path = plist_path(&f.dir, LEGACY_UNIT);
        let mut original = LEGACY_LAUNCHDAEMON_PLIST
            .replace(LEGACY_UNIT, custom)
            .replace(
                "<key>ORBIT_NODE</key>",
                &format!(
                    "<key>ORBIT_AGENT_UNIT</key><string>{custom}</string>
        <key>ProcessType</key><string>nested</string>
        <key>ORBIT_NODE</key>"
                ),
            );
        if bundle {
            original = original
                .replace(
                    "current/bin/orbit-agent",
                    "current/Orbit Agent.app/Contents/MacOS/orbit-agent",
                )
                .replace(
                    "<key>KeepAlive</key>",
                    &format!(
                        "<key>AssociatedBundleIdentifiers</key>
    <array><string>{ASSOCIATED_BUNDLE_ID}</string></array>
    <key>KeepAlive</key>"
                    ),
                );
        }
        fs::write(&path, &original).unwrap();
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), custom, bundle)
                .unwrap()
        );
        assert_eq!(host.job, custom);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            with_interactive(&original)
        );
        assert!(
            !host
                .reconcile_plist_file(Path::new(RUNTIME), custom, bundle)
                .unwrap()
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            with_interactive(&original)
        );
    }

    #[test]
    fn process_type_preserves_bare_plist_and_custom_unit() {
        assert_only_process_type_added(false);
    }

    #[test]
    fn process_type_preserves_bundle_plist_and_custom_unit() {
        assert_only_process_type_added(true);
    }

    #[test]
    fn process_type_replaces_standard_and_adaptive_in_place() {
        let expected = with_interactive(LEGACY_LAUNCHDAEMON_PLIST);
        for value in ["Standard", "Adaptive"] {
            let original = expected.replace("Interactive", value);
            let updated =
                reconcile_launchd_plist_for_bare(&original, "bundle", "live", "bare").unwrap();
            assert_eq!(updated.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn process_type_already_interactive_only_kickstarts() {
        let f = SwapFixture::new();
        let path = plist_path(&f.dir, LEGACY_UNIT);
        let original = with_interactive(LEGACY_LAUNCHDAEMON_PLIST);
        fs::write(&path, &original).unwrap();
        let mut host = f.host();
        PLIST_WRITES.set(0);
        assert!(
            !host
                .reconcile_plist_file(Path::new(RUNTIME), LEGACY_UNIT, false)
                .unwrap()
        );
        assert!(host.restart(LEGACY_UNIT));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
        assert_eq!(PLIST_WRITES.get(), 0);
        assert_eq!(
            f.control.0.borrow().calls,
            [format!("kickstart -k {LEGACY_UNIT}")]
        );
    }

    #[test]
    fn process_type_reloads_once_across_two_swaps() {
        let f = SwapFixture::new();
        PLIST_WRITES.set(0);
        for changed in [true, false] {
            let mut host = f.host();
            assert_eq!(
                host.reconcile_plist_file(Path::new(RUNTIME), LEGACY_UNIT, false)
                    .unwrap(),
                changed
            );
            assert!(host.restart(LEGACY_UNIT));
            host.commit_launch_environment().unwrap();
            assert_eq!(
                fs::read_to_string(&host.job_path).unwrap(),
                with_interactive(LEGACY_LAUNCHDAEMON_PLIST)
            );
        }
        assert_eq!(PLIST_WRITES.get(), 1);
        assert_eq!(
            f.control.0.borrow().calls,
            [
                format!("bootout {LEGACY_UNIT}"),
                format!("bootstrap {LEGACY_UNIT}"),
                format!("kickstart -k {LEGACY_UNIT}")
            ]
        );
    }

    #[test]
    fn process_type_failed_bootstrap_restores_plist_and_job() {
        let f = SwapFixture::new();
        let mut host = f.host();
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), LEGACY_UNIT, false)
                .unwrap()
        );
        f.control.0.borrow_mut().fail_next_bootstrap = true;
        assert!(!host.restart(LEGACY_UNIT));
        host.rollback_launch_environment(LEGACY_UNIT).unwrap();
        assert_eq!(
            fs::read(&host.job_path).unwrap(),
            LEGACY_LAUNCHDAEMON_PLIST.as_bytes()
        );
        assert!(host.restart(LEGACY_UNIT));
        assert!(host.active(LEGACY_UNIT));
        assert_eq!(
            f.control.0.borrow().calls,
            [
                format!("bootout {LEGACY_UNIT}"),
                format!("bootstrap {LEGACY_UNIT}"),
                format!("bootout {LEGACY_UNIT}"),
                format!("bootstrap {LEGACY_UNIT}")
            ]
        );
    }

    #[test]
    fn process_type_orbit_app_template_is_interactive() {
        let xml = include_str!("../../../../apps/macos/Resources/dev.hardimpact.orbit-agent.plist");
        let (entries, _) = parse_root_dict(xml).unwrap();
        let values: Vec<_> = entries
            .iter()
            .filter(|e| e.key == "ProcessType")
            .map(|e| &xml[e.val_start..e.val_end])
            .collect();
        assert_eq!(values, ["<string>Interactive</string>"]);
    }

    #[test]
    fn override_custom_and_current_default_never_relabel() {
        let f = SwapFixture::new();
        fs::write(
            plist_path(&f.dir, LEGACY_UNIT),
            with_interactive(LEGACY_LAUNCHDAEMON_PLIST),
        )
        .unwrap();
        let mut host = f.host();
        let root = Path::new(RUNTIME);
        assert!(
            !host
                .reconcile_plist_file(root, DEFAULT_UNIT, false)
                .unwrap()
        );
        host.explicit = Some(LEGACY_UNIT.into());
        assert!(!host.reconcile_plist_file(root, NEW_UNIT, false).unwrap());
        assert_eq!(host.job, LEGACY_UNIT);
        let custom = "dev.example.custom";
        assert_eq!(active_unit(&f.dir, Some(custom.into())), custom);
        let old = plist_path(&f.dir, LEGACY_UNIT);
        fs::write(&old, LEGACY_LAUNCHDAEMON_PLIST.replace(LEGACY_UNIT, custom)).unwrap();
        host.explicit = None;
        assert_eq!(active_unit(&f.dir, None), custom);
        assert!(host.reconcile_plist_file(root, NEW_UNIT, true).unwrap());
        assert_eq!(host.job, custom);
        assert_eq!(
            plist_label(&fs::read_to_string(old).unwrap()).unwrap().0,
            custom
        );
        assert!(!plist_path(&f.dir, NEW_UNIT).exists());
        assert!(f.control.0.borrow().calls.is_empty());
    }

    #[test]
    fn unrelated_plists_fail_closed_without_exposing_contents() {
        let f = SwapFixture::new();
        let path = plist_path(&f.dir, NEW_UNIT);
        let other = LEGACY_LAUNCHDAEMON_PLIST
            .replace(LEGACY_UNIT, NEW_UNIT)
            .replace("mini", "synthetic-private-value");
        fs::write(&path, &other).unwrap();
        for unit in [LEGACY_UNIT, NEW_UNIT] {
            let err = f
                .host()
                .reconcile_plist_file(Path::new(RUNTIME), unit, true)
                .unwrap_err();
            assert!(!err.detail.contains("synthetic-private-value"));
        }
        assert!(check_registration(&f.control, &f.dir, NEW_UNIT).is_err());
        assert!(f.control.0.borrow().calls.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), other);
        fs::remove_file(path).unwrap();
        fs::write(
            plist_path(&f.dir, LEGACY_UNIT),
            "<plist><dict><synthetic-private-value/></dict></plist>",
        )
        .unwrap();
        let err = f
            .host()
            .reconcile_plist_file(Path::new(RUNTIME), NEW_UNIT, true)
            .unwrap_err();
        assert!(!err.detail.contains("synthetic-private-value"));
    }

    #[test]
    fn relabel_commits_only_after_health_and_retires_helper_after_exit() {
        let f = SwapFixture::new();
        let mut host = f.host();
        let old = plist_path(&f.dir, LEGACY_UNIT);
        let helper = plist_path(&host.state, LEGACY_HELPER);
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), NEW_UNIT, true)
                .unwrap()
        );
        assert!(staged_relabel(&f.dir));
        assert!(f.control.0.borrow().calls.is_empty());
        assert!(host.restart(NEW_UNIT));
        assert_eq!(
            f.control.0.borrow().calls,
            [
                format!("bootout {LEGACY_UNIT}"),
                format!("bootstrap {NEW_UNIT}")
            ]
        );
        assert!(host.active(NEW_UNIT));
        finish_relabel_on(&f.control, &f.dir, &host.state).unwrap();
        assert!(old.exists() && helper.exists());
        host.commit_launch_environment().unwrap();
        assert!(!old.exists());
        assert_eq!(active_unit(&f.dir, None), NEW_UNIT);
        finish_relabel_on(&f.control, &f.dir, &host.state).unwrap();
        assert!(helper.exists());
        f.control.0.borrow_mut().helper_exited = true;
        finish_relabel_on(&f.control, &f.dir, &host.state).unwrap();
        assert!(!helper.exists());
        assert_eq!(f.control.0.borrow().loaded, [NEW_UNIT.to_owned()].into());
    }

    #[test]
    fn interrupted_relabel_replays_and_failed_bootstrap_restores_legacy() {
        for failed in [false, true] {
            let f = SwapFixture::new();
            let root = Path::new(RUNTIME);
            f.host()
                .reconcile_plist_file(root, NEW_UNIT, false)
                .unwrap();
            f.control.unload(LEGACY_UNIT).unwrap();
            // The helper lost all in-memory state between bootout and bootstrap.
            let mut retry = f.host();
            retry.reconcile_plist_file(root, NEW_UNIT, false).unwrap();
            f.control.0.borrow_mut().fail_next_bootstrap = failed;
            assert_eq!(retry.restart(NEW_UNIT), !failed);
            if failed {
                retry.rollback_launch_environment(NEW_UNIT).unwrap();
                assert!(retry.restart(NEW_UNIT));
                assert!(retry.active(NEW_UNIT));
                assert!(!plist_path(&f.dir, NEW_UNIT).exists());
                assert_eq!(
                    fs::read_to_string(plist_path(&f.dir, LEGACY_UNIT)).unwrap(),
                    LEGACY_LAUNCHDAEMON_PLIST
                );
                assert!(f.control.0.borrow().loaded.contains(LEGACY_UNIT));
            } else {
                // A reboot loaded both before the helper committed. Only
                // the staged successor proceeds to NATS.
                f.control.0.borrow_mut().loaded.insert(LEGACY_UNIT.into());
                assert!(check_registration(&f.control, &f.dir, LEGACY_UNIT).is_err());
                check_registration(&f.control, &f.dir, NEW_UNIT).unwrap();
                f.control.0.borrow_mut().helper_exited = true;
                finish_relabel_on(&f.control, &f.dir, &retry.state).unwrap();
                assert!(!plist_path(&f.dir, LEGACY_UNIT).exists());
                assert_eq!(f.control.0.borrow().loaded, [NEW_UNIT.to_owned()].into());
            }
        }
    }

    #[test]
    fn reconcile_launchd_plist_updates_program_injects_bundle_id_preserves_env_and_is_idempotent() {
        let expected_prog = "/opt/orbit-agent/current/Orbit Agent.app/Contents/MacOS/orbit-agent";
        let updated = reconcile_launchd_plist(LEGACY_LAUNCHDAEMON_PLIST, expected_prog)
            .unwrap()
            .expect("legacy plist must be reconciled");

        assert!(updated.contains(&format!("<string>{expected_prog}</string>")));
        assert!(!updated.contains("/opt/orbit-agent/current/bin/orbit-agent"));
        // Trailing ProgramArguments are preserved.
        assert!(updated.contains("<string>--state-dir</string>"));
        assert!(updated.contains("<string>/Library/Application Support/Orbit/agent</string>"));
        // AssociatedBundleIdentifiers injected.
        assert!(updated.contains("<key>AssociatedBundleIdentifiers</key>"));
        assert!(updated.contains("<string>dev.hardimpact.orbit-agent</string>"));
        // All existing keys preserved verbatim.
        assert!(
            updated.contains("<key>Label</key>\n    <string>dev.hardimpact.orbit-agent</string>")
        );
        assert!(updated.contains("<key>EnvironmentVariables</key>"));
        assert!(updated.contains("<key>ORBIT_NODE</key>\n        <string>mini</string>"));
        assert!(updated.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(updated.contains("<key>KeepAlive</key>\n    <true/>"));
        assert!(updated.contains("<string>/Library/Logs/Orbit/agent.log</string>"));
        assert!(updated.contains("<string>/Library/Logs/Orbit/agent.err.log</string>"));

        // Running reconcile again on the converged plist is an idempotent no-op!
        assert_eq!(
            reconcile_launchd_plist(&updated, expected_prog).unwrap(),
            None
        );

        // If an older AssociatedBundleIdentifiers=["dev.hardimpact.orbit"] was present,
        // dev.hardimpact.orbit-agent is prepended while keeping the old plist valid.
        let old_assoc = LEGACY_LAUNCHDAEMON_PLIST.replace(
            "</dict>\n</plist>",
            "    <key>AssociatedBundleIdentifiers</key>\n    <array>\n        <string>dev.hardimpact.orbit</string>\n    </array>\n</dict>\n</plist>",
        );
        let updated_assoc = reconcile_launchd_plist(&old_assoc, expected_prog)
            .unwrap()
            .expect("old bundle id must be updated");
        assert!(updated_assoc.contains("<string>dev.hardimpact.orbit-agent</string>"));
        assert_eq!(
            reconcile_launchd_plist(&updated_assoc, expected_prog).unwrap(),
            None
        );
    }

    #[test]
    fn launchd_host_plist_reconcile_backup_rollback_and_symlink_refusal() {
        let dir = std::env::temp_dir().join(format!("orbit-launchd-plist-{}", Uuid::new_v4()));
        let daemons = dir.join("LaunchDaemons");
        fs::create_dir_all(&daemons).unwrap();
        let plist_path = daemons.join("dev.hardimpact.orbit-agent.plist");
        fs::write(&plist_path, LEGACY_LAUNCHDAEMON_PLIST).unwrap();

        let mut host = LaunchdHost {
            control: Box::new(SystemLaunchctl),
            explicit: None,
            relabel: false,
            job: DEFAULT_UNIT.into(),
            job_path: PathBuf::new(),
            state: dir.join("state"),
            launch_daemons_dir: daemons.clone(),
            plist_backup: None,
            pending_reload: false,
        };

        // First reconcile updates file, saves backup, marks pending_reload.
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, true)
                .unwrap()
        );
        assert!(host.pending_reload);
        assert_eq!(
            fs::metadata(&plist_path).unwrap().permissions().mode() & 0o777,
            PLIST_MODE
        );
        let on_disk = fs::read_to_string(&plist_path).unwrap();
        assert!(
            on_disk.contains("/opt/orbit-agent/current/Orbit Agent.app/Contents/MacOS/orbit-agent")
        );
        assert!(on_disk.contains("dev.hardimpact.orbit-agent"));

        // Second reconcile on converged plist is a no-op (does not re-arm pending_reload).
        host.pending_reload = false;
        assert!(
            !host
                .reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, true)
                .unwrap()
        );
        assert!(!host.pending_reload);

        // Rollback restores exact pre-swap plist bytes and arms pending_reload.
        assert!(host.restore_plist_backup().unwrap());
        assert!(host.pending_reload);
        assert_eq!(
            fs::read_to_string(&plist_path).unwrap(),
            LEGACY_LAUNCHDAEMON_PLIST
        );

        // Bare -> Bare is a zero-touch no-op for a converged plist.
        fs::write(&plist_path, with_interactive(LEGACY_LAUNCHDAEMON_PLIST)).unwrap();
        host.pending_reload = false;
        assert!(
            !host
                .reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, false)
                .unwrap()
        );
        assert!(!host.pending_reload);
        assert!(host.plist_backup.is_none());

        // AppBundle -> Bare downgrade rewrites ProgramArguments[0] back to bin/orbit-agent,
        // saves backup, arms pending_reload, and rollback restores the AppBundle plist.
        let bundle_plist = reconcile_launchd_plist(
            LEGACY_LAUNCHDAEMON_PLIST,
            "/opt/orbit-agent/current/Orbit Agent.app/Contents/MacOS/orbit-agent",
        )
        .unwrap()
        .unwrap();
        fs::write(&plist_path, &bundle_plist).unwrap();
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, false)
                .unwrap()
        );
        assert!(host.pending_reload);
        let downgraded = fs::read_to_string(&plist_path).unwrap();
        assert!(downgraded.contains("<string>/opt/orbit-agent/current/bin/orbit-agent</string>"));
        assert!(!downgraded.contains("Orbit Agent.app/Contents/MacOS/orbit-agent"));
        assert!(downgraded.contains("<string>--state-dir</string>"));
        assert!(downgraded.contains("<key>ORBIT_NODE</key>\n        <string>mini</string>"));

        // Repeating Bare reconcile on the downgraded plist is a zero-touch no-op.
        host.pending_reload = false;
        assert!(
            !host
                .reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, false)
                .unwrap()
        );
        assert!(!host.pending_reload);

        // If downgrade health check fails, rollback restores the exact AppBundle plist!
        assert!(host.restore_plist_backup().unwrap());
        assert!(host.pending_reload);
        assert_eq!(fs::read_to_string(&plist_path).unwrap(), bundle_plist);

        // Symlinked plist is refused.
        let target = dir.join("elsewhere.plist");
        fs::write(&target, LEGACY_LAUNCHDAEMON_PLIST).unwrap();
        fs::remove_file(&plist_path).unwrap();
        std::os::unix::fs::symlink(&target, &plist_path).unwrap();
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, true)
                .is_err()
        );
        assert!(
            host.reconcile_plist_file(Path::new(RUNTIME), DEFAULT_UNIT, false)
                .is_err()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

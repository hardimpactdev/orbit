//! The two macOS permissions Orbit Agent needs to manage other developers' apps, as the agent itself observes them:
//! App Management (changing another developer's app) and Automation of System Events (some casks quit an app first).
//!
//! macOS has no public call that reads App Management, and it posts a notification for each denied write. So the agent
//! tests it only on an explicit request ([`AppPermissions::request`]) and otherwise learns it from real tool writes
//! ([`AppPermissions::observe_write`]). Startup, scans and status reads never test it. Automation has a silent read
//! ([`AppPermissions::refresh_automation`]).
//!
//! The state lives as long as the process. What is not known stays [`Access::Unknown`].

use std::io;
use std::os::fd::AsRawFd as _;
use std::os::macos::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use orbit_proto::ActionError;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::{host, host_remote_control::signature};

/// The error code of a Tool write that macOS App Management blocked.
pub const DENIED_CODE: &str = "tool.app_management_denied";

/// The bound on a silent Automation read.
const READ_LIMIT: Duration = Duration::from_secs(10);
/// The bound on an Automation request: macOS waits for the user's answer. `Orbit.app` waits a little longer.
const ASK_LIMIT: Duration = Duration::from_secs(110);

/// File flags that make a write fail with `EPERM` whatever the privacy permissions are.
const LOCKED_FLAGS: u32 =
    libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND | SF_RESTRICTED;
/// System Integrity Protection's flag, from `<sys/stat.h>`.
const SF_RESTRICTED: u32 = 0x0008_0000;

/// The macOS `admin` group, which Homebrew gives the apps it installs.
const ADMIN_GID: u32 = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Allowed,
    Denied,
    #[default]
    Unknown,
}

/// What `Orbit.app` shows, as `app_permissions` in the status snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Snapshot {
    pub app_management: Access,
    pub automation: Access,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    AppManagement,
    Automation,
}

/// The macOS boundary. Every answer is about this process, Orbit Agent.
pub trait Probe: Send + Sync {
    /// The apps macOS certainly guards from Orbit Agent: running, and signed by another developer. A write that
    /// succeeds on any other app proves nothing, because macOS guards neither an app of the agent's own team nor one
    /// that never ran.
    fn guarded_apps(&self) -> Vec<PathBuf>;
    /// A write to `app` that changes nothing.
    fn write_nothing(&self, app: &Path) -> io::Result<()>;
    /// The installed apps of a Homebrew cask.
    fn cask_apps(&self, token: &str) -> Vec<PathBuf>;
    /// Whether Orbit Agent may automate System Events for `primary_user`. Only `ask` lets macOS prompt.
    fn automation(&self, primary_user: Option<&str>, ask: bool) -> Result<Access, String>;
}

/// Why a Tool write failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// macOS App Management blocked the write to this app.
    AppManagement(PathBuf),
    /// Any other failure, in the manager's words.
    Manager(String),
}

impl WriteError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::AppManagement(_) => DENIED_CODE,
            Self::Manager(_) => "tool.manager_failed",
        }
    }
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AppManagement(app) => write!(
                out,
                "macOS blocked Orbit Agent from changing {} because it does not have the App Management permission. \
                 Turn on Orbit Agent in System Settings > Privacy & Security > App Management, then try again.",
                app.display()
            ),
            Self::Manager(error) => out.write_str(error),
        }
    }
}

impl From<WriteError> for ActionError {
    fn from(error: WriteError) -> Self {
        Self::coded(error.code(), error)
    }
}

pub struct AppPermissions {
    probe: Box<dyn Probe>,
    state: Mutex<Snapshot>,
    ui: watch::Sender<u64>,
}

impl AppPermissions {
    /// `ui` is the revision that pushes a fresh snapshot to `Orbit.app`.
    pub fn new(probe: Box<dyn Probe>, ui: watch::Sender<u64>) -> Self {
        Self {
            probe,
            state: Mutex::default(),
            ui,
        }
    }

    /// The last observed state. Reads memory only.
    pub fn snapshot(&self) -> Snapshot {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, change: impl FnOnce(&mut Snapshot)) {
        let changed = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = *state;
            change(&mut state);
            *state != before
        };
        if changed {
            self.ui.send_modify(|rev| *rev = rev.wrapping_add(1));
        }
    }

    /// Tests App Management or asks for Automation, because the user clicked "Allow". The error tells the user why macOS
    /// gave no answer; the state then stays as it was.
    pub fn request(
        &self,
        permission: Permission,
        primary_user: Option<&str>,
    ) -> Result<Snapshot, String> {
        match permission {
            Permission::AppManagement => {
                let access = self.test_app_management()?;
                self.set(|state| state.app_management = access);
            }
            Permission::Automation => {
                let access = self.probe.automation(primary_user, true)?;
                self.set(|state| state.automation = access);
            }
        }
        Ok(self.snapshot())
    }

    fn test_app_management(&self) -> Result<Access, String> {
        let me = Writer::of_uid(host::effective_uid());
        let app = self
            .probe
            .guarded_apps()
            .into_iter()
            .find(|app| me.may_write(app, app))
            .ok_or(
                "Orbit Agent found no app to check App Management with. Open an app from another developer, then \
                 click Allow again.",
            )?;
        match self.probe.write_nothing(&app) {
            Ok(()) => Ok(Access::Allowed),
            Err(err) if err.raw_os_error() == Some(libc::EPERM) => Ok(Access::Denied),
            Err(err) => Err(format!("Orbit Agent couldn't check App Management: {err}")),
        }
    }

    /// Reads Automation without a prompt. macOS answers only while System Events runs, so an unanswered read keeps the
    /// last known state.
    pub fn refresh_automation(&self, primary_user: Option<&str>) -> Snapshot {
        match self.probe.automation(primary_user, false) {
            Ok(access) => self.set(|state| state.automation = access),
            Err(reason) => tracing::debug!(%reason, "Automation permission not read"),
        }
        self.snapshot()
    }

    /// Runs one Tool write and learns from its result whether macOS lets Orbit Agent change apps.
    pub fn observe_write(
        &self,
        primary_user: Option<&str>,
        manager: &str,
        package: &str,
        write: impl FnOnce() -> Result<String, String>,
    ) -> Result<String, WriteError> {
        // Homebrew writes as the primary user; `mas` writes as the daemon.
        let writer = match manager {
            "brew-cask" => Writer::primary(primary_user),
            "mas" => Some(Writer::of_uid(host::effective_uid())),
            _ => return write().map_err(WriteError::Manager),
        };
        let cask = (manager == "brew-cask").then(|| package.rsplit('/').next().unwrap_or(package));
        let cask_apps = || cask.map_or_else(Vec::new, |token| self.probe.cask_apps(token));
        let guarded: Vec<_> = self
            .probe
            .guarded_apps()
            .into_iter()
            .filter_map(|app| Stamp::of(&app).map(|stamp| (app, stamp)))
            .collect();
        let mut apps = cask_apps();
        let result = write();
        let result = match result {
            Ok(out) => {
                apps.extend(cask_apps());
                if guarded.iter().any(|(app, stamp)| {
                    apps.contains(app) && Stamp::of(app).as_ref() != Some(stamp)
                }) {
                    self.set(|state| state.app_management = Access::Allowed);
                }
                Ok(out)
            }
            Err(output) => match writer.and_then(|writer| denied_app(&output, writer)) {
                Some(app) => {
                    self.set(|state| state.app_management = Access::Denied);
                    Err(WriteError::AppManagement(app))
                }
                None => Err(WriteError::Manager(output)),
            },
        };
        // A cask that quits its app has just started System Events, so macOS can answer now.
        if cask.is_some() {
            self.refresh_automation(primary_user);
        }
        result
    }
}

/// What a write to an app bundle changes on the bundle folder. Its change time is left out: opening the app also
/// moves that.
#[derive(PartialEq, Eq)]
struct Stamp {
    inode: u64,
    gid: u32,
    mode: u32,
    modified: (i64, i64),
}

impl Stamp {
    fn of(app: &Path) -> Option<Self> {
        let meta = app.symlink_metadata().ok()?;
        Some(Self {
            inode: meta.st_ino(),
            gid: meta.st_gid(),
            mode: meta.st_mode(),
            modified: (meta.st_mtime(), meta.st_mtime_nsec()),
        })
    }
}

/// The account that ran a write, for telling an App Management denial from an ordinary `EPERM`.
#[derive(Debug, Clone, Copy)]
struct Writer {
    uid: u32,
    /// Whether the account may give its files to the `admin` group.
    admin: bool,
}

impl Writer {
    fn of_uid(uid: u32) -> Self {
        Self {
            uid,
            admin: uid == 0
                || host::account_by_uid(uid).is_ok_and(|user| host::in_group(&user, ADMIN_GID)),
        }
    }

    /// The account Homebrew runs as.
    fn primary(primary_user: Option<&str>) -> Option<Self> {
        if !host::is_root() {
            return Some(Self::of_uid(host::effective_uid()));
        }
        host::primary_account(primary_user)
            .ok()
            .map(|user| Self::of_uid(user.uid))
    }

    /// Whether ownership and file flags let this account change `path` in the bundle `app`.
    fn may_write(self, app: &Path, path: &Path) -> bool {
        unlocked(app, path)
            && (self.uid == 0
                || path
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.st_uid() == self.uid))
    }
}

/// Whether `path` exists and no file flag locks it or a folder above it up to the bundle `app`.
fn unlocked(app: &Path, path: &Path) -> bool {
    path.ancestors()
        .take_while(|path| path.starts_with(app))
        .all(|path| {
            path.symlink_metadata()
                .is_ok_and(|meta| meta.st_flags() & LOCKED_FLAGS == 0)
        })
}

/// The outermost app bundle that holds `path`, for an absolute path without `..`.
fn bundle_of(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    let mut app = PathBuf::new();
    for part in path.components() {
        app.push(part);
        if app.extension().is_some_and(|ext| ext == "app") {
            return Some(app);
        }
    }
    None
}

/// The app that App Management kept `writer` from changing, when the output of a failed write proves it: macOS refused a
/// change that ownership and file flags allow. Any other failure gives `None`.
fn denied_app(output: &str, writer: Writer) -> Option<PathBuf> {
    const REFUSED: &str = "Operation not permitted";
    output.lines().map(str::trim_end).find_map(|line| {
        // Homebrew's own finding. It wrote as an account that may change the app, so only a file flag can mislead it.
        if let Some((before, _)) =
            line.split_once("' because your terminal does not have App Management permissions")
        {
            let app = bundle_of(Path::new(before.split_once(" '")?.1))?;
            return unlocked(&app, &app).then_some(app);
        }
        // `chgrp: /Applications/X.app/…: Operation not permitted`, or Ruby's
        // `Operation not permitted @ apply2files - /Applications/X.app/…`.
        let path = if let Some(before) = line.strip_suffix(REFUSED) {
            let before = before.strip_suffix(": ")?;
            &before[before.find(" /")? + 1..]
        } else {
            line.split_once(REFUSED)?.1.split_once(" - ")?.1
        };
        // Only a member may give a file to the group.
        if line.contains("chgrp: ") && !writer.admin {
            return None;
        }
        let path = Path::new(path);
        let app = bundle_of(path)?;
        writer.may_write(&app, path).then_some(app)
    })
}

/// The real Mac.
pub struct SystemProbe;

/// Where Homebrew keeps its cask records, on Apple silicon and Intel.
const CASKROOMS: [&str; 2] = ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"];

/// Asks macOS about Automation of System Events and prints its `OSStatus`. It runs in `osascript`, like Homebrew's own
/// requests, so macOS holds Orbit Agent responsible. The agent cannot ask itself: it is signed without the Apple Events
/// entitlement.
const AUTOMATION_SCRIPT: &str = r#"function run(argv) {
  ObjC.import("Foundation");
  ObjC.bindFunction("AEDeterminePermissionToAutomateTarget",
    ["int", ["void *", "unsigned int", "unsigned int", "bool"]]);
  const target = $.NSAppleEventDescriptor.descriptorWithBundleIdentifier("com.apple.systemevents");
  const any = 0x2a2a2a2a;
  return String($.AEDeterminePermissionToAutomateTarget(target.aeDesc, any, any, argv[0] === "ask"));
}"#;

/// The argv that runs [`AUTOMATION_SCRIPT`], as `run_as` in that user's GUI session.
fn automation_argv(run_as: Option<u32>, ask: bool) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(uid) = run_as {
        let uid = uid.to_string();
        let user = format!("#{uid}");
        argv.extend(
            [
                "/bin/launchctl",
                "asuser",
                &uid,
                "/usr/bin/sudo",
                "-n",
                "-H",
                "-u",
                &user,
                "--",
            ]
            .map(str::to_owned),
        );
    }
    let mode = if ask { "ask" } else { "read" };
    argv.extend(
        [
            "/usr/bin/osascript",
            "-l",
            "JavaScript",
            "-e",
            AUTOMATION_SCRIPT,
            mode,
        ]
        .map(str::to_owned),
    );
    argv
}

/// Reads the `OSStatus` of `AEDeterminePermissionToAutomateTarget`.
fn automation_access(status: &str) -> Result<Access, String> {
    match status.trim() {
        "0" => Ok(Access::Allowed),
        // `errAEEventNotPermitted`, and `errAEEventWouldRequireUserConsent`: not asked yet.
        "-1743" | "-1744" => Ok(Access::Denied),
        // `procNotFound`. Orbit Agent never starts an app to find out.
        "-600" => Err(
            "macOS can answer only while System Events is running. Open System Events, then click Allow again.".into(),
        ),
        _ => Err("macOS didn't answer the Automation request.".into()),
    }
}

impl Probe for SystemProbe {
    fn guarded_apps(&self) -> Vec<PathBuf> {
        // Without its own team the agent cannot tell another developer's app from its own.
        let Ok(team) = orbit_agent_tools::agent_install::macos_signature::resolve_trusted_team_id()
        else {
            return Vec::new();
        };
        // Developer ID, by another team.
        let requirement = format!(
            "anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists and \
             certificate leaf[field.1.2.840.113635.100.6.1.13] exists and \
             !(certificate leaf[subject.OU] = \"{team}\")"
        );
        let mut apps: Vec<PathBuf> = host::processes()
            .into_iter()
            .filter_map(|(pid, exe)| {
                let app = bundle_of(&exe).filter(|app| app.starts_with("/Applications"))?;
                (exe.parent()? == app.join("Contents/MacOS")
                    && signature::process_meets(pid, &requirement))
                .then_some(app)
            })
            .collect();
        apps.sort();
        apps.dedup();
        apps
    }

    /// Sets the bundle folder's owner and group to "no change". macOS checks App Management first, as for any `chown`.
    fn write_nothing(&self, app: &Path) -> io::Result<()> {
        // The descriptor keeps a swapped path from redirecting the call.
        let folder = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(app)?;
        // SAFETY: `folder` is an open descriptor for the length of the call.
        if unsafe { libc::fchown(folder.as_raw_fd(), libc::uid_t::MAX, libc::gid_t::MAX) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// Homebrew links each installed app from `Caskroom/<token>/<version>/<App>.app`.
    fn cask_apps(&self, token: &str) -> Vec<PathBuf> {
        let entries = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten();
        CASKROOMS
            .iter()
            .flat_map(|root| entries(Path::new(root).join(token)))
            .flat_map(|version| entries(version.path()))
            .filter_map(|link| std::fs::read_link(link.path()).ok())
            .filter(|app| bundle_of(app).as_ref() == Some(app))
            .collect()
    }

    fn automation(&self, primary_user: Option<&str>, ask: bool) -> Result<Access, String> {
        let run_as = if host::is_root() {
            Some(host::primary_account(primary_user)?.uid)
        } else {
            None
        };
        let argv = automation_argv(run_as, ask);
        let limit = if ask { ASK_LIMIT } else { READ_LIMIT };
        let mut command = orbit_command::BoundedCommand::new(&argv[0], limit);
        command.args(&argv[1..]).cancel_on(host::shutdown_flag());
        match command.run() {
            Ok(out) => automation_access(&String::from_utf8_lossy(&out.stdout)),
            Err(err) if err.is_timeout() && ask => Err(
                "macOS got no answer to the Automation request. Click Allow to ask again.".into(),
            ),
            Err(err) => Err(format!("Orbit Agent couldn't check Automation: {err}")),
        }
    }
}

#[cfg(test)]
#[path = "app_permissions_tests.rs"]
pub(in crate::macos) mod tests;

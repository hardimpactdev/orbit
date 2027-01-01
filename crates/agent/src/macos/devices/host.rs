//! What the device supervisor needs from the Mac, so tests can stand in for it.
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use orbit_agent::Uplink;
use orbit_agent_tools::agent_install::launchd::{Service, parse_print};
use orbit_proto::{ActionError, managed};
use serde_json::Value;
use tokio::sync::Notify;

use super::super::{host, host_remote_control, orders, sync::MacSync};
use super::job::{self, Desired, Job, LABELS, Missing, NO_DOMAIN, NO_SERVICE, Tools};
use orders::ToolOrderParams;

/// The account the device tools run under.
#[derive(Clone, Debug)]
pub(super) struct User {
    pub(super) uid: u32,
    pub(super) home: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sdks {
    pub(super) xcode: bool,
    pub(super) android: bool,
}

pub(super) trait Host: Send + Sync {
    fn now(&self) -> Instant {
        Instant::now()
    }
    /// The Mac's `primary_user`.
    fn primary(&self) -> Option<User>;
    /// The user who owns the console now.
    fn console(&self) -> Option<u32>;
    /// The installed Tools, or the first one in install order that is absent or not at its version.
    fn tools(&self, desired: &Desired) -> Result<Tools, Missing>;
    /// Writes one Tool as the `primary_user`. The caller holds the Mac's mutation lock.
    fn write(&self, tool: &ToolOrderParams) -> Result<Value, ActionError>;
    /// A free loopback port for the engine's next start. launchd starts the engine in a process of its own, so only the
    /// number reaches it.
    fn engine_port(&self) -> io::Result<u16> {
        super::free_port()
    }
    /// Runs `job` as `uid`.
    fn execute(&self, uid: u32, job: &Job) -> io::Result<()>;
    /// The engine's and the driver's services, `None` for one launchd does not hold.
    fn services(&self, uid: u32) -> io::Result<[Option<Service>; 2]>;
    fn sdks(&self, user: &User) -> Sdks;
    /// How many pixels of the simulator's screen one point spans.
    fn ios_scale(&self, udid: &str) -> Option<f64>;
    /// What the Hub manages on this Mac now, asked for at this moment. `None` while the Hub does not answer: the cached
    /// inventory may predate a pin.
    fn policy(&self) -> Option<managed::Inventory>;
}

pub(in crate::macos) struct LiveHost {
    user: Option<String>,
    sync: Arc<MacSync>,
    /// Wakes the full node state, which lists the installed Tools.
    installed: Arc<Notify>,
    connected: Arc<AtomicBool>,
    hub: Arc<RwLock<Option<Uplink>>>,
    /// npm's global package folder. Asking npm takes a Node start, so it is asked again only after an install.
    npm_root: Mutex<Option<PathBuf>>,
}

impl LiveHost {
    pub(in crate::macos) fn new(
        user: Option<String>,
        sync: Arc<MacSync>,
        installed: Arc<Notify>,
        connected: Arc<AtomicBool>,
        hub: Arc<RwLock<Option<Uplink>>>,
    ) -> Self {
        Self {
            user,
            sync,
            installed,
            connected,
            hub,
            npm_root: Mutex::default(),
        }
    }
}

/// Whether the selected Xcode has a working `simctl`. The Command Line Tools have none, and without either `xcrun` would
/// open an install dialog on the Mac's screen, so `works` runs only when the file is there.
pub(super) fn xcode(developer_dir: Option<&Path>, works: impl FnOnce() -> bool) -> bool {
    developer_dir.is_some_and(|dir| job::executable(&dir.join("usr/bin/simctl"))) && works()
}

/// Whether the user's Android SDK can list, create and run emulators.
pub(super) fn android(home: &Path) -> bool {
    let sdk = job::android_sdk(home);
    [
        "platform-tools/adb",
        "emulator/emulator",
        "cmdline-tools/latest/bin/avdmanager",
    ]
    .iter()
    .all(|tool| job::executable(&sdk.join(tool)))
}

impl Host for LiveHost {
    fn primary(&self) -> Option<User> {
        // Only the root daemon supervises. An agent a developer runs never touches their session.
        if !host::is_root() {
            return None;
        }
        let account = host::primary_account(self.user.as_deref()).ok()?;
        Some(User {
            uid: account.uid,
            home: PathBuf::from(account.home()),
        })
    }

    fn console(&self) -> Option<u32> {
        host::console_uid()
    }

    fn tools(&self, desired: &Desired) -> Result<Tools, Missing> {
        let user = self.user.as_deref();
        // The formula's own Node, whichever `node` comes first on the user's PATH.
        let node = host::find_program_for_user(user, "brew")
            .and_then(|brew| {
                Some(
                    Path::new(&brew)
                        .parent()?
                        .parent()?
                        .join("opt/node/bin/node"),
                )
            })
            .unwrap_or_default();
        let mut root = self.npm_root.lock().unwrap_or_else(PoisonError::into_inner);
        if root.is_none() {
            *root = host::user_command(user, "npm", &["root", "-g"])
                .and_then(host::run_probe_output)
                .ok()
                .map(|root| PathBuf::from(root.trim()))
                .filter(|root| root.is_absolute());
        }
        job::find(&node, root.as_deref(), desired)
    }

    fn write(&self, tool: &ToolOrderParams) -> Result<Value, ActionError> {
        let result =
            orders::apply_tool_write(&self.sync.permissions, self.user.as_deref(), tool, false);
        *self.npm_root.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.installed.notify_one();
        result
    }

    fn execute(&self, uid: u32, job: &Job) -> io::Result<()> {
        host_remote_control::run_as_user(
            uid,
            "--devices-user",
            &serde_json::to_vec(job)?,
            matches!(job, Job::Stop),
        )
    }

    fn services(&self, uid: u32) -> io::Result<[Option<Service>; 2]> {
        let service = |label: &str| {
            let (code, text) = job::launchctl(&["print", &format!("gui/{uid}/{label}")])?;
            match code {
                0 => Ok(Some(parse_print(&text))),
                NO_DOMAIN | NO_SERVICE => Ok(None),
                _ => Err(io::Error::other("launchd did not answer")),
            }
        };
        let [engine, driver] = LABELS;
        Ok([service(engine)?, service(driver)?])
    }

    fn policy(&self) -> Option<managed::Inventory> {
        if !self.connected.load(Ordering::Relaxed) {
            return None;
        }
        let hub = self.hub.read().ok()?.clone()?;
        tokio::runtime::Handle::current()
            .block_on(self.sync.sync_policy_from_hub(&hub))
            .inspect_err(|err| tracing::debug!(%err, "no policy for the postponed Node update"))
            .ok()
    }

    fn ios_scale(&self, udid: &str) -> Option<f64> {
        let args = ["simctl", "getenv", udid, "SIMULATOR_MAINSCREEN_SCALE"];
        host::user_command(self.user.as_deref(), "/usr/bin/xcrun", &args)
            .and_then(host::run_probe_output)
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|scale| (1.0..=8.0).contains(scale))
    }

    fn sdks(&self, user: &User) -> Sdks {
        let developer_dir = {
            let mut command = std::process::Command::new("/usr/bin/xcode-select");
            command.arg("-p");
            host::run_probe_output(command).ok()
        };
        Sdks {
            xcode: xcode(
                developer_dir.as_deref().map(|dir| Path::new(dir.trim())),
                || {
                    host::user_command(self.user.as_deref(), "/usr/bin/xcrun", &["simctl", "help"])
                        .and_then(host::run_probe_output)
                        .is_ok()
                },
            ),
            android: android(&user.home),
        }
    }
}

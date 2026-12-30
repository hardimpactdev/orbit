//! The LaunchAgents of the device tools. Everything in the user's home runs after dropping privileges to that user.
use std::{
    fs,
    io::{self, Read as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use orbit_proto::tool_pins::DEVICE_TOOLS;
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::super::orders::ToolOrderParams;

/// The engine that serves simulators and emulators (`expo-device-hub`).
pub(super) const ENGINE: &str = "dev.hardimpact.orbit.devices.engine";
/// The driver that controls them for agents (`agent-device`).
pub(super) const DRIVER: &str = "dev.hardimpact.orbit.devices.driver";
pub(super) const LABELS: [&str; 2] = [ENGINE, DRIVER];

const ENGINE_ENTRY: &str = "dist/server/cli.mjs";
/// What `agent-device` itself starts as its daemon. launchd needs it in the foreground.
const DRIVER_ENTRY: &str = "dist/src/internal/daemon.js";

/// `launchctl` exits with these when the login session or the service is gone.
pub(super) const NO_DOMAIN: i32 = 112;
pub(super) const NO_SERVICE: i32 = 113;

const DRAIN_POLL: Duration = Duration::from_millis(200);
/// launchd kills a job 20 seconds after it asked it to stop.
const DRAIN_LIMIT: Duration = Duration::from_secs(24);
const LAUNCHCTL_LIMIT: Duration = Duration::from_secs(10);

/// Where the console user keeps the device tools' state: definitions, logs and the driver's `daemon.json`.
///
/// The definitions stay out of `~/Library/LaunchAgents`, where launchd would load them at every login by itself, also
/// after the switch went off. The Orbit Agent loads them once it knows that the user owns the console.
pub(super) fn state_dir(home: &Path) -> PathBuf {
    home.join(".orbit/devices")
}

pub(super) fn android_sdk(home: &Path) -> PathBuf {
    home.join("Library/Android/sdk")
}

pub(super) fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
}

/// The installed device tools at their pinned versions. A difference restarts the services.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Tools {
    /// Resolved, so a Homebrew upgrade changes it.
    node: PathBuf,
    engine: Package,
    driver: Package,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Package {
    version: String,
    entry: PathBuf,
}

/// The versions the Hub wants of the npm packages. This build's pins until a Tool order names another, so a Mac whose
/// Agent is older than its Hub keeps what the Hub installed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Desired {
    engine: String,
    driver: String,
}

impl Default for Desired {
    fn default() -> Self {
        let [_, engine, driver] = DEVICE_TOOLS.map(|tool| tool.version.unwrap_or_default().into());
        Self { engine, driver }
    }
}

impl Desired {
    /// Takes the version a Tool order names for a device package.
    pub(super) fn follow(&mut self, manager: &str, package: &str, version: Option<&str>) {
        let [_, engine, driver] = &DEVICE_TOOLS;
        let Some(version) = version.filter(|v| orbit_proto::tool_pins::valid_exact_version(v))
        else {
            return;
        };
        for (tool, wanted) in [(engine, &mut self.engine), (driver, &mut self.driver)] {
            if (tool.manager, tool.package) == (manager, package) {
                *wanted = version.into();
            }
        }
    }
}

/// A Tool to install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Missing {
    pub(super) manager: &'static str,
    pub(super) package: &'static str,
    pub(super) version: Option<String>,
}

impl Missing {
    /// Homebrew's Node, to install or update.
    pub(super) fn node() -> Self {
        let [node, ..] = &DEVICE_TOOLS;
        Self {
            manager: node.manager,
            package: node.package,
            version: None,
        }
    }

    /// The write that installs it, as the Hub would order it.
    pub(super) fn order(&self) -> ToolOrderParams {
        ToolOrderParams {
            id: None,
            manager: self.manager.into(),
            package: self.package.into(),
            desired_version: self.version.clone(),
            package_owned: true,
            release: None,
            devices: true,
        }
    }
}

/// Finds the device tools from Homebrew's `node` and npm's global package folder, or the first one to install.
pub(super) fn find(
    node: &Path,
    npm_root: Option<&Path>,
    desired: &Desired,
) -> Result<Tools, Missing> {
    let [_, engine, driver] = &DEVICE_TOOLS;
    let node = node
        .canonicalize()
        .ok()
        .filter(|path| executable(path))
        .ok_or_else(Missing::node)?;
    let package = |tool: &orbit_proto::tool_pins::DeviceTool, wanted: &String, entry: &str| {
        #[derive(Deserialize)]
        struct Manifest {
            version: String,
        }
        npm_root
            .map(|root| root.join(tool.package))
            .and_then(|root| {
                let manifest = fs::read(root.join("package.json")).ok()?;
                let Manifest { version } = serde_json::from_slice(&manifest).ok()?;
                let entry = root.join(entry);
                (version == *wanted && entry.is_file()).then_some(Package { version, entry })
            })
            .ok_or(Missing {
                manager: tool.manager,
                package: tool.package,
                version: Some(wanted.clone()),
            })
    };
    Ok(Tools {
        node,
        engine: package(engine, &desired.engine, ENGINE_ENTRY)?,
        driver: package(driver, &desired.driver, DRIVER_ENTRY)?,
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Job {
    /// Replaces both services.
    Start { tools: Tools, engine_port: u16 },
    /// Stops both services and removes their definitions and the driver's credential.
    Stop,
}

impl Job {
    /// Runs as the owner of `home`. `launchctl` answers the exit code of one call.
    pub(super) fn apply(
        &self,
        home: &Path,
        uid: u32,
        mut launchctl: impl FnMut(&[&str]) -> io::Result<i32>,
    ) -> io::Result<()> {
        let dir = state_dir(home);
        stop(&dir, uid, &mut launchctl)?;
        let Self::Start { tools, engine_port } = self else {
            return Ok(());
        };
        private_dir(&dir, uid)?;
        for (label, definition) in definitions(home, tools, *engine_port) {
            let log = dir.join(format!("{label}.log"));
            remove(&log)?;
            let plist = dir.join(format!("{label}.plist"));
            let mut bytes = Vec::new();
            definition
                .to_writer_xml(&mut bytes)
                .map_err(io::Error::other)?;
            orbit_atomic_file::publish_file(&plist, &bytes, 0o600)?;
            let plist = plist.to_str().ok_or(io::ErrorKind::InvalidInput)?;
            if launchctl(&["bootstrap", &format!("gui/{uid}"), plist])? != 0 {
                // Never leave one of the two running.
                stop(&dir, uid, &mut launchctl)?;
                return Err(io::Error::other("launchd did not load a device tool"));
            }
        }
        Ok(())
    }
}

/// Asks both services to stop before it waits for either, and goes on with one when the other fails.
fn stop(
    dir: &Path,
    uid: u32,
    launchctl: &mut impl FnMut(&[&str]) -> io::Result<i32>,
) -> io::Result<()> {
    let services = LABELS.map(|label| format!("gui/{uid}/{label}"));
    // The exit code does not tell a stopped job from one still stopping. Only `print` shows that it is gone.
    let asked = services
        .each_ref()
        .map(|service| launchctl(&["bootout", service]).map(|_| ()));
    let deadline = Instant::now() + DRAIN_LIMIT;
    let mut gone = |service: &str| loop {
        match launchctl(&["print", service])? {
            NO_DOMAIN | NO_SERVICE => return Ok(()),
            _ if Instant::now() >= deadline => {
                return Err(io::Error::other("a device tool did not stop"));
            }
            _ => std::thread::sleep(DRAIN_POLL),
        }
    };
    let mut stopped = Ok(());
    for ((label, service), asked) in LABELS.iter().zip(&services).zip(asked) {
        // One that was not asked is not waited for.
        let ended = asked
            .and_then(|()| gone(service))
            .and_then(|()| remove(&dir.join(format!("{label}.plist"))));
        stopped = stopped.and(ended);
    }
    stopped?;
    remove(&dir.join("daemon.json"))
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn private_dir(dir: &Path, uid: u32) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(io::Error::other(
            "the device tools' folder is not the user's own",
        ));
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

/// Both definitions. The SDK folders are fixed, so an SDK installed later works without a restart.
fn definitions(home: &Path, tools: &Tools, engine_port: u16) -> [(&'static str, Value); 2] {
    let dir = state_dir(home);
    let text = |path: &Path| path.display().to_string();
    let sdk = text(&android_sdk(home));
    let node_bin = text(tools.node.parent().unwrap_or(Path::new("/")));
    let path = format!(
        "{sdk}/platform-tools:{sdk}/emulator:/Applications/Android Studio.app/Contents/jbr/Contents/Home/bin:{node_bin}:{}",
        super::super::host::BREW_PATH
    );
    let definition = |label: &str, args: Vec<String>, env: &[(&str, String)]| {
        let mut vars = Dictionary::new();
        vars.insert("PATH".into(), path.clone().into());
        vars.insert("ANDROID_HOME".into(), sdk.clone().into());
        for (key, value) in env {
            vars.insert((*key).into(), value.clone().into());
        }
        let mut job = Dictionary::new();
        job.insert("Label".into(), label.into());
        job.insert(
            "ProgramArguments".into(),
            Value::Array(args.into_iter().map(Value::String).collect()),
        );
        job.insert("EnvironmentVariables".into(), vars.into());
        job.insert("WorkingDirectory".into(), text(&dir).into());
        job.insert("RunAtLoad".into(), true.into());
        job.insert("KeepAlive".into(), true.into());
        // Video streams need more than a background job's share.
        job.insert("ProcessType".into(), "Interactive".into());
        job.insert("Umask".into(), 0o077_i64.into());
        job.insert("StandardOutPath".into(), "/dev/null".into());
        job.insert(
            "StandardErrorPath".into(),
            text(&dir.join(format!("{label}.log"))).into(),
        );
        Value::Dictionary(job)
    };
    [
        (
            ENGINE,
            definition(
                ENGINE,
                vec![
                    text(&tools.node),
                    text(&tools.engine.entry),
                    "--host".into(),
                    "127.0.0.1".into(),
                    "--port".into(),
                    engine_port.to_string(),
                    "--hide-sidebar".into(),
                    "--hide-boot-device".into(),
                ],
                &[("EXPO_DEVICE_HUB_STATE_DIR", text(&dir.join("engine")))],
            ),
        ),
        (
            DRIVER,
            // It binds a free port on 127.0.0.1 and writes it to daemon.json with its bearer.
            definition(
                DRIVER,
                vec![text(&tools.node), text(&tools.driver.entry)],
                &[
                    ("AGENT_DEVICE_STATE_DIR", text(&dir)),
                    ("AGENT_DEVICE_DAEMON_SERVER_MODE", "http".into()),
                    ("AGENT_DEVICE_DAEMON_IDLE_TIMEOUT_MS", "0".into()),
                    ("AGENT_DEVICE_NO_UPDATE_NOTIFIER", "1".into()),
                ],
            ),
        ),
    ]
}

/// What the driver writes about its running daemon. No `Debug`: it holds the bearer.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Daemon {
    pub(super) pid: u32,
    pub(super) http_port: u16,
    pub(super) token: Zeroizing<String>,
}

/// Reads the driver's `daemon.json`, or nothing unless the file and its folder are private to the user.
pub(super) fn daemon(home: &Path, uid: u32) -> Option<Daemon> {
    let dir = state_dir(home);
    let private = |meta: &fs::Metadata| meta.uid() == uid && meta.mode() & 0o077 == 0;
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && private(&m)) {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK)
        .open(dir.join("daemon.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || !private(&meta) {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(64 * 1024).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice::<Daemon>(&bytes)
        .ok()
        .filter(|daemon| daemon.http_port != 0 && !daemon.token.trim().is_empty())
}

/// The console user's side of [`Job`]: `orbit-agent --devices-user`, with the job on standard input.
pub(crate) fn user_main() -> anyhow::Result<std::process::ExitCode> {
    let uid = super::super::host::effective_uid();
    anyhow::ensure!(uid != 0, "device tool setup requires an unprivileged user");
    let home =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("missing HOME"))?);
    anyhow::ensure!(home.is_absolute(), "invalid HOME");
    let job: Job = serde_json::from_reader(io::stdin().lock())?;
    job.apply(&home, uid, |args| launchctl(args).map(|(code, _)| code))?;
    Ok(std::process::ExitCode::SUCCESS)
}

/// The exit code and output of one `launchctl` call.
pub(super) fn launchctl(args: &[&str]) -> io::Result<(i32, String)> {
    let mut command = orbit_command::BoundedCommand::new("/bin/launchctl", LAUNCHCTL_LIMIT);
    command.args(args).output_limit(1024 * 1024);
    let output = command
        .run()
        .map_err(|_| io::Error::other("launchctl did not answer"))?;
    let code = output
        .code()
        .ok_or_else(|| io::Error::other("launchctl was stopped"))?;
    Ok((code, String::from_utf8_lossy(&output.stdout).into_owned()))
}

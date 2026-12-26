//! The LaunchAgents of the device tools. Everything in the user's home runs after dropping privileges to that user.
use std::{
    fs,
    io::{self, Read as _},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
    },
    path::{Path, PathBuf},
    time::Duration,
};

use orbit_proto::tool_pins::{DEVICE_TOOLS, DeviceTool};
use plist::{Dictionary, Value};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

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

/// launchd kills a job 20 seconds after it asked it to stop.
const DRAIN_POLL: Duration = Duration::from_millis(200);
const DRAIN_POLLS: usize = 150;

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

/// Finds the device tools from Homebrew's `node` and npm's global package folder, or the first one to install.
pub(super) fn find(node: &Path, npm_root: Option<&Path>) -> Result<Tools, &'static DeviceTool> {
    let [node_tool, engine, driver] = &DEVICE_TOOLS;
    let node = node
        .canonicalize()
        .ok()
        .filter(|path| executable(path))
        .ok_or(node_tool)?;
    let package = |tool: &'static DeviceTool, entry: &str| {
        #[derive(Deserialize)]
        struct Manifest {
            version: String,
        }
        let root = npm_root.ok_or(tool)?.join(tool.package);
        let manifest = fs::read(root.join("package.json")).map_err(|_| tool)?;
        let version = serde_json::from_slice::<Manifest>(&manifest)
            .map_err(|_| tool)?
            .version;
        let entry = root.join(entry);
        if tool.version.is_some_and(|pin| pin != version) || !entry.is_file() {
            return Err(tool);
        }
        Ok(Package { version, entry })
    };
    Ok(Tools {
        node,
        engine: package(engine, ENGINE_ENTRY)?,
        driver: package(driver, DRIVER_ENTRY)?,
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

fn stop(
    dir: &Path,
    uid: u32,
    launchctl: &mut impl FnMut(&[&str]) -> io::Result<i32>,
) -> io::Result<()> {
    let mut stopped = Ok(());
    for label in LABELS {
        let service = format!("gui/{uid}/{label}");
        // Its exit code does not tell a stopped job from one still stopping. Only `print` shows that it is gone.
        launchctl(&["bootout", &service])?;
        let mut polls = 0;
        loop {
            match launchctl(&["print", &service])? {
                NO_DOMAIN | NO_SERVICE => break,
                _ if polls == DRAIN_POLLS => {
                    stopped = Err(io::Error::other("a device tool did not stop"));
                    break;
                }
                _ => {
                    polls += 1;
                    std::thread::sleep(DRAIN_POLL);
                }
            }
        }
        remove(&dir.join(format!("{label}.plist")))?;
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
    let mut command = orbit_command::BoundedCommand::new("/bin/launchctl", Duration::from_secs(30));
    command.args(args).output_limit(1024 * 1024);
    let output = command
        .run()
        .map_err(|_| io::Error::other("launchctl did not answer"))?;
    let code = output
        .code()
        .ok_or_else(|| io::Error::other("launchctl was stopped"))?;
    Ok((code, String::from_utf8_lossy(&output.stdout).into_owned()))
}

//! The screen view's switch: `~/.conn/screen.json`, off by default.
//!
//! The file sits in the user's home, outside the state folder (`--state-dir`, `--base-dir`,
//! `/opt/conn-server/state`), so a template's state wipe leaves the user's choice alone.
//! `CONN_SCREEN_CONFIG_PATH` names another file, for tests and isolated runs.
//!
//! `conn-server screen status | enable | disable` reads and writes it. The server reads it on
//! every `GET /api/screen/*`, and every second while a viewer watches, so a change needs no
//! restart and `disable` closes live viewers.
//!
//! `conn-server screen install-agent [<Factory Portal.app>]` installs the helper's LaunchAgent for
//! a guest image. It leaves `screen.json` alone: the screen view stays off until `enable`.

use std::{
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// Names another config file.
pub const CONFIG_PATH_ENV: &str = "CONN_SCREEN_CONFIG_PATH";
/// The largest config file read; anything bigger is not ours.
const MAX_CONFIG_BYTES: u64 = 64 * 1024;

/// What `screen.json` holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The helper's socket; [`default_socket_path`] when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<PathBuf>,
}

/// Where the config and the helper's socket are, resolved once from the environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenPaths {
    /// `None` when neither `CONN_SCREEN_CONFIG_PATH` nor `HOME` names a place: the screen view
    /// then stays off.
    pub config: Option<PathBuf>,
    /// The default socket when the config names none.
    pub default_socket: Option<PathBuf>,
}

impl ScreenPaths {
    /// From `CONN_SCREEN_CONFIG_PATH` and `HOME`. No passwd lookup: without `HOME` there is no
    /// home.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_vars(|name| std::env::var_os(name))
    }

    fn from_vars(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Self {
        let env = |name| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let home = env("HOME").filter(|home| home.is_absolute());
        Self {
            config: env(CONFIG_PATH_ENV).or_else(|| home.as_deref().map(default_config_path)),
            default_socket: home.as_deref().map(default_socket_path),
        }
    }

    /// The socket `config` points at.
    #[must_use]
    pub fn socket(&self, config: &ScreenConfig) -> Option<PathBuf> {
        config
            .socket_path
            .clone()
            .or_else(|| self.default_socket.clone())
    }
}

/// `<home>/.conn/screen.json`.
#[must_use]
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(".conn").join("screen.json")
}

/// `<home>/.conn/run/screen.sock`, where `Factory Portal.app` listens.
#[must_use]
pub fn default_socket_path(home: &Path) -> PathBuf {
    home.join(".conn").join("run").join("screen.sock")
}

/// Whether this build can serve the screen view at all.
#[must_use]
pub const fn platform_supported() -> bool {
    cfg!(target_os = "macos")
}

/// Reads `path`. A missing file is the default (off). Blocking: call it off the runtime thread.
///
/// # Errors
/// An unreadable, oversized or malformed file. Callers treat that as off.
pub fn load(path: &Path) -> io::Result<ScreenConfig> {
    let bytes = match std::fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_CONFIG_BYTES => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "screen config is too large",
            ));
        }
        Ok(_) => std::fs::read(path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ScreenConfig::default());
        }
        Err(error) => return Err(error),
    };
    serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Writes `config` to `path` (0600), creating its folder (0700). Blocking.
///
/// # Errors
/// The folder or file cannot be written.
pub fn save(path: &Path, config: &ScreenConfig) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        create_private_dir(dir)?;
    }
    let mut json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
    json.push(b'\n');
    conn_support::fs::write_private(path, &json)
}

#[cfg(unix)]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// `conn-server screen <status|enable|disable>`: the process exit code.
#[must_use]
pub fn cli_main(args: &[String]) -> i32 {
    let paths = ScreenPaths::from_env();
    match run_cli(args, &paths, platform_supported()) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err((code, text)) => {
            eprintln!("conn-server screen: {text}");
            code
        }
    }
}

const USAGE: &str =
    "usage: conn-server screen <status|enable|disable|install-agent [<Factory Portal.app>]>";

fn run_cli(args: &[String], paths: &ScreenPaths, supported: bool) -> Result<String, (i32, String)> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute());
    let bundled = bundled_helper();
    run_cli_with(
        args,
        paths,
        supported,
        home.as_deref(),
        bundled.as_deref(),
        launchctl,
    )
}

fn run_cli_with(
    args: &[String],
    paths: &ScreenPaths,
    supported: bool,
    home: Option<&Path>,
    bundled: Option<&Path>,
    launchctl: impl Fn(&[&str]) -> io::Result<bool>,
) -> Result<String, (i32, String)> {
    if let [word, rest @ ..] = args
        && word == "install-agent"
        && rest.len() <= 1
    {
        if !supported {
            return Err((1, "Factory Portal needs macOS".into()));
        }
        let app = match rest.first() {
            Some(app) => PathBuf::from(app),
            None => bundled
                .map(Path::to_path_buf)
                .ok_or((1, "name the Factory Portal.app to install".into()))?,
        };
        let home = home.ok_or((1, "HOME is not set".into()))?;
        return install_agent(paths, home, &app, launchctl).map_err(|error| (1, error));
    }
    let [word] = args else {
        return Err((2, USAGE.into()));
    };
    let Some(config_path) = paths.config.as_deref() else {
        return Err((1, format!("no config file: set HOME or {CONFIG_PATH_ENV}")));
    };
    let current = load(config_path)
        .map_err(|error| (1, format!("cannot read {}: {error}", config_path.display())));
    match word.as_str() {
        "status" => {
            let config = current?;
            let socket = paths.socket(&config);
            let present = socket.as_deref().is_some_and(is_socket);
            Ok(serde_json::json!({
                "available": supported,
                "enabled": supported && config.enabled,
                "config": config_path,
                "socket": socket,
                "socketPresent": present,
                "bundledHelper": bundled,
            })
            .to_string())
        }
        "enable" | "disable" => {
            let enabled = word == "enable";
            if enabled && !supported {
                return Err((1, "the screen view needs macOS".into()));
            }
            // A malformed file is replaced: the user asked for a state, and the old file
            // could not say one.
            let mut config = current.unwrap_or_default();
            config.enabled = enabled;
            save(config_path, &config).map_err(|error| {
                (
                    1,
                    format!("cannot write {}: {error}", config_path.display()),
                )
            })?;
            Ok(format!(
                "screen view {} ({})",
                if enabled { "enabled" } else { "disabled" },
                config_path.display()
            ))
        }
        _ => Err((2, USAGE.into())),
    }
}

/// The helper's launchd label and bundle ID.
pub const AGENT_LABEL: &str = "com.nckrtl.conn-screen";

/// `Conn Server.app/Contents/Helpers/Factory Portal.app`, beside this executable.
fn bundled_helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    bundled_helper_for(&exe)
}

fn bundled_helper_for(exe: &Path) -> Option<PathBuf> {
    let helper_beside = |path: &Path| {
        let app = path
            .parent()?
            .parent()?
            .join("Helpers")
            .join("Factory Portal.app");
        app.join("Contents/MacOS/ConnScreen")
            .is_file()
            .then_some(app)
    };
    helper_beside(exe).or_else(|| {
        let resolved = std::fs::canonicalize(exe).ok()?;
        (resolved != exe)
            .then(|| helper_beside(&resolved))
            .flatten()
    })
}

/// Fills the LaunchAgent template that ships in `Factory Portal.app/Contents/Resources`.
fn render_agent(template: &str, app: &Path, socket: &Path, log: &Path) -> Result<String, String> {
    let mut plist = template.to_owned();
    for (placeholder, path) in [
        ("__APP_PATH__", app),
        ("__SOCKET_PATH__", socket),
        ("__LOG_PATH__", log),
    ] {
        let text = path
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
        let escaped = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        plist = plist.replace(placeholder, &escaped);
    }
    // Every placeholder is a `__NAME__` inside a `<string>`.
    if plist.contains(">__") {
        return Err("the LaunchAgent template has a placeholder this version does not know".into());
    }
    Ok(plist)
}

/// Writes `~/Library/LaunchAgents/com.nckrtl.conn-screen.plist` for `app`, with the socket's
/// folder (0700) and the log's, then loads it in the user's GUI session through `launchctl`.
fn install_agent(
    paths: &ScreenPaths,
    home: &Path,
    app: &Path,
    launchctl: impl Fn(&[&str]) -> io::Result<bool>,
) -> Result<String, String> {
    let app = std::fs::canonicalize(app)
        .map_err(|error| format!("cannot find {}: {error}", app.display()))?;
    if !app.join("Contents/MacOS/ConnScreen").is_file() {
        return Err(format!("{} is not a Factory Portal.app", app.display()));
    }
    let template_path = app.join(format!("Contents/Resources/{AGENT_LABEL}.plist"));
    let template = std::fs::read_to_string(&template_path)
        .map_err(|error| format!("cannot read {}: {error}", template_path.display()))?;
    let config = match paths.config.as_deref() {
        Some(path) => {
            load(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?
        }
        None => ScreenConfig::default(),
    };
    let socket = config
        .socket_path
        .unwrap_or_else(|| default_socket_path(home));
    let log = home.join("Library/Logs/factory-portal.log");
    let plist = render_agent(&template, &app, &socket, &log)?;
    let agent = home.join(format!("Library/LaunchAgents/{AGENT_LABEL}.plist"));
    let io_error = |path: &Path| {
        let path = path.display().to_string();
        move |error: io::Error| format!("cannot write {path}: {error}")
    };
    if let Some(dir) = socket.parent() {
        let default_dir = default_socket_path(home);
        prepare_socket_dir(dir, default_dir.parent() == Some(dir))?;
    }
    for dir in [log.parent(), agent.parent()].into_iter().flatten() {
        std::fs::create_dir_all(dir).map_err(io_error(dir))?;
    }
    let uid = rustix::process::getuid().as_raw();
    // A loaded older copy goes first; when none is loaded this fails, which is fine.
    let _ = launchctl(&["bootout", &format!("gui/{uid}/{AGENT_LABEL}")]);
    if let Some(launch_agents_dir) = agent.parent() {
        remove_legacy_conn_screen_agents(launch_agents_dir, uid, &launchctl);
    }
    conn_support::fs::write_private(&agent, plist.as_bytes()).map_err(io_error(&agent))?;
    let agent_arg = agent.to_string_lossy();
    match launchctl(&["bootstrap", &format!("gui/{uid}"), &agent_arg]) {
        Ok(true) => Ok(format!(
            "installed Factory Portal LaunchAgent {} (socket {}); run `conn-server screen enable` to turn the screen view on",
            agent.display(),
            socket.display()
        )),
        Ok(false) => Err(format!("launchctl bootstrap gui/{uid} {agent_arg} failed")),
        Err(error) => Err(format!("cannot run launchctl: {error}")),
    }
}

/// Removes any leftover LaunchAgent plist that still points at `ConnScreen.app`, booting out its
/// job first if its label differs from [`AGENT_LABEL`].
fn remove_legacy_conn_screen_agents(
    launch_agents_dir: &Path,
    uid: u32,
    launchctl: &impl Fn(&[&str]) -> io::Result<bool>,
) {
    let Ok(entries) = std::fs::read_dir(launch_agents_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("plist") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !contents.contains("ConnScreen.app/Contents/MacOS/ConnScreen") {
            continue;
        }
        if let Some(label) = extract_plist_label(&contents)
            && label != AGENT_LABEL
        {
            let _ = launchctl(&["bootout", &format!("gui/{uid}/{label}")]);
        }
        let _ = std::fs::remove_file(&path);
    }
}

/// Reads the `<string>` value of `<key>Label</key>` from an XML plist when it is a safe launchd
/// label.
fn extract_plist_label(plist: &str) -> Option<&str> {
    let after_key = plist.split_once("<key>Label</key>")?.1;
    let after_open = after_key.split_once("<string>")?.1;
    let label = after_open.split_once("</string>")?.0.trim();
    let valid = !label.is_empty()
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
    valid.then_some(label)
}

/// Makes the socket's folder private, since the helper refuses one that others may enter.
///
/// A new folder, or the default `~/.conn/run`, becomes 0700. An existing custom folder, such as
/// `/tmp`, is never changed: when others may enter it, this fails and says so.
fn prepare_socket_dir(dir: &Path, is_default: bool) -> Result<(), String> {
    let io_error = |error: io::Error| format!("cannot write {}: {error}", dir.display());
    let existed = std::fs::symlink_metadata(dir).is_ok();
    create_private_dir(dir).map_err(io_error)?;
    if !existed || is_default {
        return set_mode(dir, 0o700).map_err(io_error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir)
            .map_err(io_error)?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "the socket folder {} is open to other users (mode {:o}); \
                 make it 0700 or set socket_path in a private folder",
                dir.display(),
                mode & 0o777
            ));
        }
    }
    Ok(())
}

fn launchctl(args: &[&str]) -> io::Result<bool> {
    std::process::Command::new("/bin/launchctl")
        .args(args)
        .stdout(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Whether `path` is a Unix socket. Blocking.
#[must_use]
pub fn is_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

/// A private folder for one test, removed when dropped.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct Scratch(PathBuf);

#[cfg(test)]
impl Scratch {
    pub(crate) fn new() -> Self {
        // Short: a Unix socket path inside it must stay under the 104-byte macOS limit.
        let dir = std::env::temp_dir().join(format!("scr-{}", crate::auth::random_hex(6)));
        create_private_dir(&dir).expect("scratch folder");
        Self(dir)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(dir: &Path) -> ScreenPaths {
        ScreenPaths {
            config: Some(dir.join("conf").join("screen.json")),
            default_socket: Some(dir.join("screen.sock")),
        }
    }

    fn args(word: &str) -> Vec<String> {
        vec![word.to_owned()]
    }

    #[test]
    fn the_config_lives_in_home_unless_the_variable_names_another() {
        let from_home = ScreenPaths::from_vars(|name| (name == "HOME").then(|| "/Users/n".into()));
        assert_eq!(
            from_home.config.as_deref(),
            Some(Path::new("/Users/n/.conn/screen.json")),
            "the default config is in ~/.conn"
        );
        assert_eq!(
            from_home.default_socket.as_deref(),
            Some(Path::new("/Users/n/.conn/run/screen.sock")),
            "the default socket is in ~/.conn/run"
        );
        let overridden = ScreenPaths::from_vars(|name| match name {
            "HOME" => Some("/Users/n".into()),
            CONFIG_PATH_ENV => Some("/tmp/x.json".into()),
            _ => None,
        });
        assert_eq!(
            overridden.config.as_deref(),
            Some(Path::new("/tmp/x.json")),
            "the variable wins"
        );
        let homeless = ScreenPaths::from_vars(|name| (name == "HOME").then(|| "relative".into()));
        assert_eq!(homeless.config, None, "a relative HOME names no home");
    }

    #[test]
    fn a_missing_file_is_off_and_a_malformed_one_fails() {
        let dir = Scratch::new();
        let path = dir.path().join("screen.json");
        assert_eq!(
            load(&path).unwrap(),
            ScreenConfig::default(),
            "missing is off"
        );
        std::fs::write(&path, b"{\"enabled\": tru").unwrap();
        assert!(
            load(&path).is_err(),
            "malformed fails, so callers keep it off"
        );
        std::fs::write(&path, b"{\"enabled\": true, \"other\": 1}").unwrap();
        assert!(load(&path).is_err(), "unknown fields are refused");
    }

    #[test]
    fn enable_and_disable_write_a_private_file() {
        let dir = Scratch::new();
        let paths = paths(dir.path());
        run_cli(&args("enable"), &paths, true).unwrap();
        let path = paths.config.clone().unwrap();
        assert!(load(&path).unwrap().enabled, "enable turns it on");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "only the user reads it");
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "only the user enters its folder");
        }
        let status: serde_json::Value =
            serde_json::from_str(&run_cli(&args("status"), &paths, true).unwrap()).unwrap();
        assert_eq!(status["enabled"], true, "status reads it");
        assert_eq!(status["socketPresent"], false, "no helper listens");
        run_cli(&args("disable"), &paths, true).unwrap();
        assert!(!load(&path).unwrap().enabled, "disable turns it off");
    }

    #[test]
    fn install_agent_fills_the_template_and_bootstraps_it() {
        let dir = Scratch::new();
        let home = dir.path().join("home");
        let app = dir.path().join("A & B").join("Factory Portal.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        std::fs::write(app.join("Contents/MacOS/ConnScreen"), b"").unwrap();
        std::fs::write(
            app.join(format!("Contents/Resources/{AGENT_LABEL}.plist")),
            include_str!("../../../macos/ConnScreen/Resources/com.nckrtl.conn-screen.plist"),
        )
        .unwrap();
        let paths = ScreenPaths {
            config: Some(home.join(".conn/screen.json")),
            default_socket: None,
        };
        let calls = std::sync::Mutex::new(Vec::new());
        let text = install_agent(&paths, &home, &app, |args| {
            calls.lock().unwrap().push(args.join(" "));
            Ok(true)
        })
        .unwrap();
        assert!(
            text.contains("Factory Portal") && text.contains("screen enable"),
            "names Factory Portal and says it is still off: {text}"
        );
        let plist =
            std::fs::read_to_string(home.join(format!("Library/LaunchAgents/{AGENT_LABEL}.plist")))
                .unwrap();
        assert!(
            !plist.contains("__"),
            "every placeholder is filled: {plist}"
        );
        let app = std::fs::canonicalize(&app).unwrap();
        let app_xml = app.to_str().unwrap().replace('&', "&amp;");
        assert!(plist.contains(&format!(
            "<string>{app_xml}/Contents/MacOS/ConnScreen</string>"
        )));
        let socket = home.join(".conn/run/screen.sock");
        assert!(plist.contains(&format!("<string>{}</string>", socket.display())));
        assert!(
            plist.contains("Library/Logs/factory-portal.log"),
            "logs: {plist}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(home.join(".conn/run"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "the socket folder is private");
        }
        let calls = calls.into_inner().unwrap();
        assert_eq!(calls.len(), 2, "{calls:?}");
        assert!(calls[0].starts_with("bootout gui/"), "{calls:?}");
        assert!(
            calls[1].starts_with("bootstrap gui/") && calls[1].ends_with(".plist"),
            "{calls:?}"
        );
        assert!(
            !load(paths.config.as_deref().unwrap()).unwrap().enabled,
            "still off"
        );
        assert!(
            install_agent(&paths, &home, dir.path(), |_| Ok(true)).is_err(),
            "a folder that is not Factory Portal.app is refused"
        );
        assert!(
            render_agent("<string>__NEW__</string>", &app, &socket, &socket).is_err(),
            "an unknown placeholder is refused"
        );
    }

    #[test]
    fn install_agent_removes_leftover_conn_screen_launch_agents() {
        let dir = Scratch::new();
        let home = dir.path().join("home");
        let agents_dir = home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents_dir).unwrap();

        let legacy_same = agents_dir.join(format!("{AGENT_LABEL}.plist"));
        std::fs::write(
            &legacy_same,
            "<plist><dict><key>Label</key><string>com.nckrtl.conn-screen</string>\
             <key>ProgramArguments</key><array><string>/opt/conn-screen/ConnScreen.app/Contents/MacOS/ConnScreen</string></array>\
             </dict></plist>",
        )
        .unwrap();
        let legacy_extra = agents_dir.join("com.nckrtl.legacy-screen.plist");
        std::fs::write(
            &legacy_extra,
            "<plist><dict><key>Label</key><string>com.nckrtl.legacy-screen</string>\
             <key>ProgramArguments</key><array><string>/opt/conn-screen/ConnScreen.app/Contents/MacOS/ConnScreen</string></array>\
             </dict></plist>",
        )
        .unwrap();
        let unrelated = agents_dir.join("com.nckrtl.conn-server.plist");
        std::fs::write(
            &unrelated,
            "<plist><dict><key>Label</key><string>com.nckrtl.conn-server</string></dict></plist>",
        )
        .unwrap();

        let app = dir.path().join("Factory Portal.app");
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources")).unwrap();
        std::fs::write(app.join("Contents/MacOS/ConnScreen"), b"").unwrap();
        std::fs::write(
            app.join(format!("Contents/Resources/{AGENT_LABEL}.plist")),
            include_str!("../../../macos/ConnScreen/Resources/com.nckrtl.conn-screen.plist"),
        )
        .unwrap();
        let paths = ScreenPaths {
            config: Some(home.join(".conn/screen.json")),
            default_socket: None,
        };
        let calls = std::sync::Mutex::new(Vec::new());
        install_agent(&paths, &home, &app, |args| {
            calls.lock().unwrap().push(args.join(" "));
            Ok(true)
        })
        .unwrap();

        let installed = std::fs::read_to_string(&legacy_same).unwrap();
        assert!(
            installed.contains("Factory Portal.app/Contents/MacOS/ConnScreen"),
            "replaced with Factory Portal.app: {installed}"
        );
        assert!(
            !legacy_extra.exists(),
            "leftover ConnScreen.app plist was removed"
        );
        assert!(unrelated.exists(), "unrelated LaunchAgent is kept");
        let calls = calls.into_inner().unwrap();
        assert!(
            calls
                .iter()
                .any(|call| call.ends_with("/com.nckrtl.conn-screen")
                    && call.starts_with("bootout ")),
            "booted out main label: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| {
                call.ends_with("/com.nckrtl.legacy-screen") && call.starts_with("bootout ")
            }),
            "booted out leftover legacy label: {calls:?}"
        );
        assert!(
            calls
                .last()
                .is_some_and(|call| call.starts_with("bootstrap gui/")),
            "bootstrapped new plist last: {calls:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_custom_socket_folder_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = Scratch::new();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        set_mode(&shared, 0o1777).unwrap();
        let error = prepare_socket_dir(&shared, false).unwrap_err();
        assert!(error.contains("open to other users"), "says why: {error}");
        assert_eq!(
            std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777,
            0o1777,
            "an existing custom folder is left alone"
        );
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        set_mode(&private, 0o700).unwrap();
        prepare_socket_dir(&private, false).unwrap();
        assert_eq!(mode(&private), 0o700, "a private custom folder is fine");
        let new = dir.path().join("new").join("run");
        prepare_socket_dir(&new, false).unwrap();
        assert_eq!(mode(&new), 0o700, "a new folder is made private");
        let default = dir.path().join("default");
        std::fs::create_dir(&default).unwrap();
        set_mode(&default, 0o755).unwrap();
        prepare_socket_dir(&default, true).unwrap();
        assert_eq!(mode(&default), 0o700, "the default folder is made private");
    }

    #[test]
    fn enable_needs_macos_and_bad_words_print_usage() {
        let dir = Scratch::new();
        let paths = paths(dir.path());
        let (code, text) = run_cli(&args("enable"), &paths, false).unwrap_err();
        assert_eq!(code, 1, "enable fails off macOS");
        assert!(text.contains("macOS"), "and says why: {text}");
        assert!(
            run_cli(&args("disable"), &paths, false).is_ok(),
            "disable always works"
        );
        let status: serde_json::Value =
            serde_json::from_str(&run_cli(&args("status"), &paths, false).unwrap()).unwrap();
        assert_eq!(status["available"], false, "off macOS it is unavailable");
        assert_eq!(
            run_cli(&[], &paths, true).unwrap_err().0,
            2,
            "a word is needed"
        );
        assert_eq!(
            run_cli(&args("on"), &paths, true).unwrap_err().0,
            2,
            "unknown word"
        );
    }

    #[test]
    fn bundled_helper_is_found_from_app_bundle_and_used_by_install_agent_and_status() {
        let dir = Scratch::new();
        let home = dir.path().join("home");
        let bundle = dir.path().join("Conn Server.app");
        let exe = bundle.join("Contents/MacOS/conn-server");
        let helper = bundle.join("Contents/Helpers/Factory Portal.app");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(bundled_helper_for(&exe), None, "absent helper returns None");

        std::fs::create_dir_all(helper.join("Contents/MacOS")).unwrap();
        std::fs::create_dir_all(helper.join("Contents/Resources")).unwrap();
        std::fs::write(helper.join("Contents/MacOS/ConnScreen"), b"").unwrap();
        std::fs::write(
            helper.join(format!("Contents/Resources/{AGENT_LABEL}.plist")),
            include_str!("../../../macos/ConnScreen/Resources/com.nckrtl.conn-screen.plist"),
        )
        .unwrap();

        let found = bundled_helper_for(&exe).expect("bundled helper inside Conn Server.app");
        assert_eq!(found, helper);

        #[cfg(unix)]
        {
            let link = dir.path().join("conn-server-link");
            std::os::unix::fs::symlink(&exe, &link).unwrap();
            assert_eq!(
                bundled_helper_for(&link).map(|p| std::fs::canonicalize(p).unwrap()),
                Some(std::fs::canonicalize(&helper).unwrap()),
                "symlinked conn-server still finds the bundled helper"
            );
        }

        let paths = ScreenPaths {
            config: Some(home.join(".conn/screen.json")),
            default_socket: Some(home.join(".conn/run/screen.sock")),
        };

        let status_with: serde_json::Value = serde_json::from_str(
            &run_cli_with(
                &args("status"),
                &paths,
                true,
                Some(&home),
                Some(&found),
                |_| Ok(true),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            status_with["bundledHelper"],
            found.to_string_lossy().as_ref(),
            "status reports bundledHelper path when present"
        );

        let status_without: serde_json::Value = serde_json::from_str(
            &run_cli_with(&args("status"), &paths, true, Some(&home), None, |_| {
                Ok(true)
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            status_without["bundledHelper"],
            serde_json::Value::Null,
            "status reports null bundledHelper when absent"
        );

        let calls = std::sync::Mutex::new(Vec::new());
        let installed_msg = run_cli_with(
            &args("install-agent"),
            &paths,
            true,
            Some(&home),
            Some(&found),
            |args| {
                calls.lock().unwrap().push(args.join(" "));
                Ok(true)
            },
        )
        .unwrap();
        assert!(
            installed_msg.contains("Factory Portal"),
            "install-agent without path installs bundled helper: {installed_msg}"
        );
        let plist =
            std::fs::read_to_string(home.join(format!("Library/LaunchAgents/{AGENT_LABEL}.plist")))
                .unwrap();
        let canonical_helper = std::fs::canonicalize(&helper).unwrap();
        assert!(
            plist.contains(&format!(
                "<string>{}/Contents/MacOS/ConnScreen</string>",
                canonical_helper.display()
            )),
            "LaunchAgent points at bundled Factory Portal.app: {plist}"
        );
        let calls = calls.into_inner().unwrap();
        assert!(
            calls
                .last()
                .is_some_and(|c| c.starts_with("bootstrap gui/")),
            "bootstrapped LaunchAgent: {calls:?}"
        );

        let missing_err = run_cli_with(
            &args("install-agent"),
            &paths,
            true,
            Some(&home),
            None,
            |_| Ok(true),
        )
        .unwrap_err();
        assert_eq!(missing_err.0, 1);
        assert!(
            missing_err.1.contains("Factory Portal.app"),
            "missing bundled helper asks for a path: {}",
            missing_err.1
        );
    }
}

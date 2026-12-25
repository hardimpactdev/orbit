//! `orbit-remote-control install` installs the socket-activated
//! helper before the KeepAlive service in the logged-in user's GUI session.

use std::{
    io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

use orbit_atomic_file::Publish;

use crate::config::{self, CONFIG_PATH_ENV, Paths};

/// The service's launchd label and bundle id.
pub const SERVICE_LABEL: &str = "dev.hardimpact.orbit.remote-control";
/// The helper's launchd label and bundle id.
pub const HELPER_LABEL: &str = "dev.hardimpact.orbit.remote-control.helper";
/// The helper bundle inside Orbit Remote Control.app.
pub const HELPER_BUNDLE: &str = "Contents/Helpers/Orbit Remote Control Helper.app";
const SERVICE_EXECUTABLE: &str = "Contents/MacOS/orbit-remote-control";
const HELPER_EXECUTABLE: &str = "Contents/MacOS/orbit-remote-control-helper";

/// Fills `__NAME__` placeholders with XML-escaped paths. Fails on a placeholder left over.
///
/// # Errors
/// A path is not UTF-8, or the template has a placeholder this version does not know.
pub fn render(template: &str, values: &[(&str, &Path)]) -> Result<String, String> {
    let mut plist = template.to_owned();
    for (placeholder, path) in values {
        let text = path
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
        let escaped = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        plist = plist.replace(placeholder, &escaped);
    }
    if plist.contains(">__") {
        return Err("the LaunchAgent template has a placeholder this version does not know".into());
    }
    Ok(plist)
}

/// The Orbit Remote Control.app this executable runs from.
#[must_use]
pub fn bundled_app() -> Option<PathBuf> {
    let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    app.join(SERVICE_EXECUTABLE).is_file().then_some(app)
}

/// Installs and loads both agents for `app` in `home`'s GUI session. `launchctl` runs one
/// `launchctl` command. For bootout, return `Ok(false)` only if the job is absent.
///
/// # Errors
/// What failed, in a sentence.
pub fn install(
    app: &Path,
    home: &Path,
    uid: u32,
    launchctl: impl Fn(&[&str]) -> io::Result<bool>,
) -> Result<String, String> {
    install_mode(app, home, uid, launchctl, Mode::Vm, None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Host,
    Vm,
}

/// The value of [`CONFIG_PATH_ENV`] the installed service runs with, if any. Orbit.app reads the same entry.
///
/// # Errors
/// The installed LaunchAgent is unreadable, so nobody knows which switch is in use.
fn installed_config(agent: &Path) -> Result<Option<PathBuf>, String> {
    let failed = |e: &dyn std::fmt::Display| {
        format!(
            "cannot read the installed {}: {e}. Remove it to install with the standard config.json",
            agent.display()
        )
    };
    let bytes = match std::fs::read(agent) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(failed(&e)),
    };
    let agent: plist::Dictionary = plist::from_bytes(&bytes).map_err(|e| failed(&e))?;
    Ok(agent
        .get("EnvironmentVariables")
        .and_then(|env| env.as_dictionary()?.get(CONFIG_PATH_ENV)?.as_string())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from))
}

/// [`install`] for either mode. `config` is the value of [`CONFIG_PATH_ENV`], which the installed service gets
/// too. Without it, the path an earlier install chose stays: the Technician installs updates without it.
///
/// # Errors
/// What failed, in a sentence.
pub fn install_mode(
    app: &Path,
    home: &Path,
    uid: u32,
    launchctl: impl Fn(&[&str]) -> io::Result<bool>,
    mode: Mode,
    config: Option<PathBuf>,
) -> Result<String, String> {
    let app =
        std::fs::canonicalize(app).map_err(|e| format!("cannot find {}: {e}", app.display()))?;
    if app.file_name().and_then(|name| name.to_str()) != Some("Orbit Remote Control.app") {
        return Err(format!(
            "{} is not an Orbit Remote Control.app bundle",
            app.display()
        ));
    }
    let helper = app.join(HELPER_BUNDLE);
    for exe in [app.join(SERVICE_EXECUTABLE), helper.join(HELPER_EXECUTABLE)] {
        if !exe
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        {
            return Err(format!(
                "{} is not an Orbit Remote Control.app bundle: missing or non-executable {}",
                app.display(),
                exe.display()
            ));
        }
    }
    let read = |path: PathBuf| {
        std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    let service_template = read(app.join(format!("Contents/Resources/{SERVICE_LABEL}.plist")))?;
    let helper_template = read(helper.join(format!("Contents/Resources/{HELPER_LABEL}.plist")))?;

    let agents = home.join("Library/LaunchAgents");
    let standard = match mode {
        Mode::Vm => Paths::under(home),
        Mode::Host => Paths::host(home),
    };
    let installed = installed_config(&agents.join(format!("{SERVICE_LABEL}.plist")))?;
    let config = config.filter(|path| !path.as_os_str().is_empty());
    let paths = standard
        .clone()
        .with_config(config.or_else(|| installed.clone()))?;
    let (service_template, helper_template) = if mode == Mode::Host {
        // Specialize only the installed plists. The signed templates also serve VM installs.
        let service = service_template.replace("<!-- HOST_ARGUMENT -->", "<string>--host</string>");
        let helper = helper_template
            .replace(
                "<!-- HOST_ARGUMENT -->",
                "<string>--socket</string><string>__SOCKET_PATH__</string>",
            )
            .replace(
                "<!-- HOST_STATUS -->",
                r#"<key>Status</key><dict>
            <key>SockPathName</key><string>__STATUS_PATH__</string>
            <key>SockPathMode</key><integer>384</integer></dict>"#,
            );
        if service == service_template
            || !helper.contains("__STATUS_PATH__")
            || !helper.contains("--socket")
        {
            return Err("unsupported host LaunchAgent template".into());
        }
        (service, helper)
    } else {
        (service_template, helper_template)
    };
    let migrate = |paths: &Paths| {
        config::migrate(paths).map_err(|e| format!("cannot migrate the screen switch: {e}"))
    };
    migrate(&paths)?;
    let missing = |path: &Path| {
        path.try_exists()
            .map(|exists| !exists)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))
    };
    // A host's first switch is on. One that only moves to another file keeps its state.
    let mut first = config::ScreenConfig {
        enabled: true,
        socket_path: None,
    };
    if mode == Mode::Host && missing(&paths.screen)? {
        let before = standard.clone().with_config(installed)?;
        migrate(&before)?;
        if !missing(&before.screen)? {
            first = config::load_screen(&before.screen).map_err(|e| format!("cannot read {e}"))?;
        }
    }
    let screen = config::load_screen(&paths.screen).map_err(|e| format!("cannot read {e}"))?;
    let socket = screen
        .socket_path
        .filter(|_| mode == Mode::Vm)
        .unwrap_or_else(|| paths.default_socket.clone());
    let logs = home.join("Library/Logs");
    // Empty means the standard file, whatever the login session's environment says.
    let config_entry = if paths.screen == standard.screen {
        Path::new("")
    } else {
        &paths.screen
    };
    let service_plist = render(
        &service_template,
        &[
            ("__EXECUTABLE_PATH__", &app.join(SERVICE_EXECUTABLE)),
            ("__CONFIG_PATH__", config_entry),
            ("__LOG_PATH__", &logs.join("orbit-remote-control.log")),
        ],
    )?;
    let helper_plist = render(
        &helper_template,
        &[
            ("__APP_PATH__", &helper),
            ("__SOCKET_PATH__", &socket),
            ("__STATUS_PATH__", &socket.with_file_name("status.sock")),
            (
                "__LOG_PATH__",
                &logs.join("orbit-remote-control-helper.log"),
            ),
        ],
    )?;

    let write_error = |path: &Path| {
        let path = path.display().to_string();
        move |e: io::Error| format!("cannot write {path}: {e}")
    };
    if let Some(dir) = paths.hub_key.parent() {
        config::create_private_dir(dir).map_err(write_error(dir))?;
    }
    if let Some(dir) = socket.parent() {
        prepare_socket_dir(dir, Some(dir) == paths.default_socket.parent())
            .map_err(write_error(dir))?;
    }
    for dir in [&logs, &agents] {
        std::fs::create_dir_all(dir).map_err(write_error(dir))?;
    }
    let domain = format!("gui/{uid}");
    let bootout = |label: &str| {
        // An absent job is normal on first install.
        launchctl(&["bootout", &format!("{domain}/{label}")])
            .map_err(|e| format!("cannot boot out {label}: {e}"))
    };
    if mode == Mode::Host {
        // A switch that exists keeps its state.
        let first = serde_json::to_vec(&first).map_err(|e| write_error(&paths.screen)(e.into()))?;
        match Publish::new(0o600)
            .create_parent(0o700)
            .no_replace()
            .write(&paths.screen, &first)
        {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(write_error(&paths.screen)(e));
            }
            _ => {}
        }
    }
    if mode == Mode::Vm {
        // launchd reads these again at login. Neither old job may reclaim the socket.
        for label in ["com.nckrtl.remote-control", "com.nckrtl.conn-screen"] {
            bootout(label)?;
            let path = agents.join(format!("{label}.plist"));
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot remove {}: {e}", path.display())),
            }
        }
    }
    let mut loaded = Vec::new();
    // The helper first: the service dials it only for a viewer, but it should be there by then.
    for (label, plist) in [(HELPER_LABEL, helper_plist), (SERVICE_LABEL, service_plist)] {
        bootout(label)?;
        let path = agents.join(format!("{label}.plist"));
        // Whole or not at all: the next install reads the config path from it.
        Publish::new(0o644)
            .write(&path, plist.as_bytes())
            .map_err(write_error(&path))?;
        let arg = path.to_string_lossy();
        match launchctl(&["bootstrap", &domain, &arg]) {
            Ok(true) => loaded.push(path.display().to_string()),
            Ok(false) => return Err(format!("launchctl bootstrap {domain} {arg} failed")),
            Err(e) => return Err(format!("cannot run launchctl: {e}")),
        }
    }
    Ok(format!(
        "installed and loaded {} (helper socket {})",
        loaded.join(" and "),
        socket.display()
    ))
}

/// Makes the socket's folder private, since the helper refuses one others may enter. A new
/// folder, or the default `~/.orbit/remote-control`, becomes 0700; an existing custom folder is left as it is.
fn prepare_socket_dir(dir: &Path, is_default: bool) -> io::Result<()> {
    let existed = std::fs::symlink_metadata(dir).is_ok();
    config::create_private_dir(dir)?;
    if !existed || is_default {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;

    use super::*;

    const SERVICE_TEMPLATE: &str =
        include_str!("../resources/dev.hardimpact.orbit.remote-control.plist");
    const HELPER_TEMPLATE: &str =
        include_str!("../macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist");

    fn fake_app(root: &Path) -> PathBuf {
        let app = root.join("Orbit Remote Control.app");
        let helper = app.join(HELPER_BUNDLE);
        for (path, text) in [
            (app.join(SERVICE_EXECUTABLE), ""),
            (helper.join(HELPER_EXECUTABLE), ""),
            (
                app.join(format!("Contents/Resources/{SERVICE_LABEL}.plist")),
                SERVICE_TEMPLATE,
            ),
            (
                helper.join(format!("Contents/Resources/{HELPER_LABEL}.plist")),
                HELPER_TEMPLATE,
            ),
        ] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            if text.is_empty() {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        app
    }

    #[test]
    fn both_templates_render_completely() {
        let service = render(
            SERVICE_TEMPLATE,
            &[
                (
                    "__EXECUTABLE_PATH__",
                    Path::new("/A & B/orbit-remote-control"),
                ),
                ("__CONFIG_PATH__", Path::new("")),
                ("__LOG_PATH__", Path::new("/l.log")),
            ],
        )
        .unwrap();
        assert!(service.contains("<string>/A &amp; B/orbit-remote-control</string>"));
        assert!(
            service.contains("<key>KeepAlive</key>\n\t<true/>"),
            "the service stays alive"
        );
        let helper = render(
            HELPER_TEMPLATE,
            &[
                ("__APP_PATH__", Path::new("/h.app")),
                ("__SOCKET_PATH__", Path::new("/s.sock")),
                ("__LOG_PATH__", Path::new("/l.log")),
            ],
        )
        .unwrap();
        assert!(
            helper.contains("<string>dev.hardimpact.orbit.remote-control.helper</string>"),
            "helper label"
        );
        assert!(
            !helper.contains("<key>KeepAlive</key>"),
            "socket-activated only"
        );
        assert!(
            render(SERVICE_TEMPLATE, &[]).is_err(),
            "placeholders must all be filled"
        );
    }

    #[test]
    fn host_install_keeps_factory_and_pins_both_socket_paths() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let agents = home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        let old = agents.join("com.nckrtl.conn-screen.plist");
        std::fs::write(&old, "untouched").unwrap();
        let app = fake_app(root.path());
        let calls = RefCell::new(Vec::new());
        let install = || {
            install_mode(
                &app,
                &home,
                501,
                |args| {
                    calls.borrow_mut().push(args.join(" "));
                    Ok(true)
                },
                Mode::Host,
                None,
            )
            .unwrap()
        };
        install();
        let paths = Paths::host(&home);
        assert!(config::load_screen(&paths.screen).unwrap().enabled);
        let mode = std::fs::metadata(&paths.screen)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::write(&paths.screen, br#"{"enabled":false}"#).unwrap();
        install();
        assert!(!config::load_screen(&paths.screen).unwrap().enabled);
        assert_eq!(
            calls
                .borrow()
                .iter()
                .filter(|s| s.starts_with("bootstrap"))
                .count(),
            4
        );
        assert!(calls.borrow().iter().all(|s| !s.contains("com.nckrtl")));
        assert_eq!(std::fs::read_to_string(old).unwrap(), "untouched");
        assert!(!home.join(".conn").exists());
        let plist = |label| std::fs::read_to_string(agents.join(format!("{label}.plist"))).unwrap();
        assert!(plist(SERVICE_LABEL).contains("<string>--host</string>"));
        let helper = plist(HELPER_LABEL);
        assert!(helper.contains("<string>--socket</string>"));
        assert!(helper.contains(".orbit/remote-control/screen.sock"));
        assert!(helper.contains(".orbit/remote-control/status.sock"));
        assert!(helper.contains("/Library/Logs/orbit-remote-control-helper.log<"));
        assert!(plist(SERVICE_LABEL).contains("/Library/Logs/orbit-remote-control.log<"));
        let service = agents.join(format!("{SERVICE_LABEL}.plist"));
        assert_eq!(installed_config(&service), Ok(None));
    }

    #[test]
    fn install_moves_the_switch_before_it_would_create_or_read_one() {
        for (mode, old, enabled) in [
            (Mode::Host, ".orbit/remote-control/screen.json", false),
            (Mode::Vm, ".conn/screen.json", true),
        ] {
            let root = tempfile::tempdir().unwrap();
            let home = root.path().join("home");
            let old = home.join(old);
            std::fs::create_dir_all(old.parent().unwrap()).unwrap();
            let app = fake_app(root.path());
            let install = || install_mode(&app, &home, 501, |_| Ok(true), mode, None);

            // A switch nobody can read is never replaced by the host's default, on.
            std::fs::write(&old, "{").unwrap();
            assert!(install().unwrap_err().contains("cannot migrate"));
            std::fs::write(&old, format!(r#"{{"enabled":{enabled}}}"#)).unwrap();
            install().unwrap();
            let config = home.join(".orbit/remote-control/config.json");
            assert_eq!(config::load_screen(&config).unwrap().enabled, enabled);
            assert!(!old.exists());
        }
    }

    /// Installs a host in `root`'s home, with [`CONFIG_PATH_ENV`] set to `config`.
    pub(crate) fn install_host(root: &Path, config: Option<&Path>) -> Result<Paths, String> {
        let home = root.join("home");
        let app = fake_app(root);
        let config = config.map(Path::to_path_buf);
        install_mode(&app, &home, 501, |_| Ok(true), Mode::Host, config)?;
        // What launchd starts the service with.
        let agent = home.join(format!("Library/LaunchAgents/{SERVICE_LABEL}.plist"));
        Paths::host(&home).with_config(installed_config(&agent)?)
    }

    #[test]
    fn install_hands_the_config_override_to_the_service_and_updates_keep_it() {
        let root = tempfile::tempdir().unwrap();
        let standard = Paths::host(&root.path().join("home"));
        let custom = root.path().join("a & b/remote.json");
        let install = |config| install_host(root.path(), config);
        let enabled = |path: &Path| config::load_screen(path).unwrap().enabled;

        assert!(install(Some(Path::new("remote.json"))).is_err());
        assert_eq!(install(Some(&custom)).unwrap().screen, custom);
        assert!(enabled(&custom));
        assert!(!standard.screen.exists());

        // The Technician's update has no such variable. The paused switch stays the one in use.
        std::fs::write(&custom, r#"{"enabled":false}"#).unwrap();
        for unset in [None, Some(Path::new(""))] {
            assert_eq!(install(unset).unwrap().screen, custom);
            assert!(!enabled(&custom));
            assert!(!standard.screen.exists());
        }

        // Moving to a file that does not exist yet keeps the pause, in both directions.
        assert_eq!(install(Some(&standard.screen)).unwrap(), standard);
        assert!(!enabled(&standard.screen));
        std::fs::remove_file(&custom).unwrap();
        assert_eq!(install(Some(&custom)).unwrap().screen, custom);
        assert!(!enabled(&custom));

        // An unreadable LaunchAgent does not fall back to another switch.
        let agent = format!("home/Library/LaunchAgents/{SERVICE_LABEL}.plist");
        std::fs::write(root.path().join(agent), "<plist>").unwrap();
        assert!(
            install(None)
                .unwrap_err()
                .contains("cannot read the installed")
        );
    }

    #[test]
    fn naming_the_standard_config_path_still_migrates_a_paused_host() {
        let root = tempfile::tempdir().unwrap();
        let standard = Paths::host(&root.path().join("home"));
        let [old] = standard.legacy_screen.as_slice() else {
            panic!("one old file")
        };
        config::create_private_dir(old.parent().unwrap()).unwrap();
        std::fs::write(old, r#"{"enabled":false}"#).unwrap();
        for _ in 0..2 {
            let paths = install_host(root.path(), Some(&standard.screen)).unwrap();
            assert_eq!(paths, standard);
            assert!(!config::load_screen(&paths.screen).unwrap().enabled);
            assert!(!old.exists());
        }
    }

    #[test]
    fn install_writes_and_loads_both_agents() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let app = fake_app(root.path());
        let calls = RefCell::new(Vec::new());
        let message = install(&app, &home, 501, |args| {
            calls.borrow_mut().push(args.join(" "));
            Ok(!args.first().is_some_and(|a| *a == "bootout"))
        })
        .unwrap();
        assert!(message.contains("installed"), "{message}");
        let agents = home.join("Library/LaunchAgents");
        let calls = calls.into_inner();
        assert_eq!(
            calls,
            vec![
                "bootout gui/501/com.nckrtl.remote-control".to_owned(),
                "bootout gui/501/com.nckrtl.conn-screen".to_owned(),
                "bootout gui/501/dev.hardimpact.orbit.remote-control.helper".to_owned(),
                format!(
                    "bootstrap gui/501 {}",
                    agents
                        .join("dev.hardimpact.orbit.remote-control.helper.plist")
                        .display()
                ),
                "bootout gui/501/dev.hardimpact.orbit.remote-control".to_owned(),
                format!(
                    "bootstrap gui/501 {}",
                    agents
                        .join("dev.hardimpact.orbit.remote-control.plist")
                        .display()
                ),
            ]
        );
        let app = std::fs::canonicalize(app).unwrap();
        let helper = std::fs::read_to_string(
            agents.join("dev.hardimpact.orbit.remote-control.helper.plist"),
        )
        .unwrap();
        assert!(helper.contains(&format!(
            "{}/Contents/MacOS/orbit-remote-control-helper",
            app.join(HELPER_BUNDLE).display()
        )));
        assert!(
            helper.contains(
                &home
                    .join(".orbit/remote-control/screen.sock")
                    .display()
                    .to_string()
            )
        );
        let service =
            std::fs::read_to_string(agents.join("dev.hardimpact.orbit.remote-control.plist"))
                .unwrap();
        assert!(service.contains("<string>dev.hardimpact.orbit.remote-control</string>"));
        assert!(service.contains(&app.join(SERVICE_EXECUTABLE).display().to_string()));
        let dir = home.join(".orbit/remote-control");
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert!(
            !dir.join("config.json").exists(),
            "a VM's missing switch stays off"
        );
        assert!(!home.join(".conn").exists());
    }

    #[test]
    fn upgrade_retires_legacy_jobs_before_bootstrap_and_can_repeat() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let agents = home.join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).unwrap();
        let app = fake_app(root.path());
        let legacy = ["com.nckrtl.remote-control", "com.nckrtl.conn-screen"];
        for label in legacy {
            std::fs::write(agents.join(format!("{label}.plist")), "old").unwrap();
        }
        for _ in 0..2 {
            let calls = RefCell::new(Vec::new());
            install(&app, &home, 501, |args| {
                if args[0] == "bootstrap" {
                    for label in legacy {
                        assert!(!agents.join(format!("{label}.plist")).try_exists().unwrap());
                        assert!(calls.borrow().contains(&format!("bootout gui/501/{label}")));
                    }
                }
                calls.borrow_mut().push(args.join(" "));
                Ok(true)
            })
            .unwrap();
            let calls = calls.into_inner();
            let loads: Vec<_> = calls
                .iter()
                .filter(|c| c.starts_with("bootstrap "))
                .collect();
            assert_eq!(loads.len(), 2);
            assert!(loads[0].ends_with("/dev.hardimpact.orbit.remote-control.helper.plist"));
            assert!(loads[1].ends_with("/dev.hardimpact.orbit.remote-control.plist"));
        }
    }

    #[test]
    fn failed_legacy_cleanup_prevents_bootstrap() {
        let root = tempfile::tempdir().unwrap();
        let app = fake_app(root.path());
        let blocked = root
            .path()
            .join("Library/LaunchAgents/com.nckrtl.conn-screen.plist");
        std::fs::create_dir_all(&blocked).unwrap();
        let err = install(&app, root.path(), 501, |args| {
            assert_eq!(args[0], "bootout");
            Ok(true)
        })
        .unwrap_err();
        assert!(
            err.contains("cannot remove") && err.contains("com.nckrtl.conn-screen.plist"),
            "{err}"
        );
    }

    #[test]
    fn install_refuses_invalid_bundle_before_touching_jobs() {
        let root = tempfile::tempdir().unwrap();
        let app = fake_app(root.path());
        let refuse = |path: &Path| {
            install(path, root.path(), 501, |_| panic!("unexpected launchctl")).unwrap_err()
        };
        assert!(refuse(root.path()).contains("Orbit Remote Control.app"));
        for exe in [
            app.join(HELPER_BUNDLE).join(HELPER_EXECUTABLE),
            app.join(SERVICE_EXECUTABLE),
        ] {
            std::fs::remove_file(&exe).unwrap();
            assert!(refuse(&app).contains(&exe.display().to_string()));
        }
    }
}

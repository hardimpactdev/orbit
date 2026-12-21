//! `remote-control install`: sets up both LaunchAgents for the user who logs in to the VM.
//!
//! 1. The service, `com.nckrtl.remote-control`, from `Contents/Resources` of Remote Control.app,
//!    with `KeepAlive`.
//! 2. The helper, `com.nckrtl.conn-screen`, from the helper bundle's `Contents/Resources`: the
//!    same label, socket and bundle id as the agent Factory installs, so it takes that agent's
//!    place. It stays socket-activated, with no `KeepAlive`.
//!
//! Both older jobs are booted out first. `~/.orbit/remote-control` and the socket's folder are
//! created with mode 0700. `screen.json` is left alone.

use std::{
    io,
    path::{Path, PathBuf},
};

use crate::config::{self, Paths};

/// The service's launchd label and bundle id.
pub const SERVICE_LABEL: &str = "com.nckrtl.remote-control";
/// The helper's launchd label and bundle id, shared with Factory's copy.
pub const HELPER_LABEL: &str = "com.nckrtl.conn-screen";
/// The helper bundle inside Remote Control.app.
pub const HELPER_BUNDLE: &str = "Contents/Helpers/Remote Control Helper.app";
const SERVICE_EXECUTABLE: &str = "Contents/MacOS/remote-control";
const HELPER_EXECUTABLE: &str = "Contents/MacOS/ConnScreen";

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

/// The Remote Control.app this executable runs from.
#[must_use]
pub fn bundled_app() -> Option<PathBuf> {
    let exe = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    app.join(SERVICE_EXECUTABLE).is_file().then_some(app)
}

/// Installs and loads both agents for `app` in `home`'s GUI session. `launchctl` runs one
/// `launchctl` command and says whether it succeeded.
///
/// # Errors
/// What failed, in a sentence.
pub fn install(
    app: &Path,
    home: &Path,
    uid: u32,
    launchctl: impl Fn(&[&str]) -> io::Result<bool>,
) -> Result<String, String> {
    let app =
        std::fs::canonicalize(app).map_err(|e| format!("cannot find {}: {e}", app.display()))?;
    let helper = app.join(HELPER_BUNDLE);
    for exe in [app.join(SERVICE_EXECUTABLE), helper.join(HELPER_EXECUTABLE)] {
        if !exe.is_file() {
            return Err(format!(
                "{} is not a Remote Control.app: no {}",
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

    let paths = Paths::under(home);
    let screen = config::load_screen(&paths.screen).map_err(|e| format!("cannot read {e}"))?;
    let socket = screen
        .socket_path
        .unwrap_or_else(|| paths.default_socket.clone());
    let logs = home.join("Library/Logs");
    let service_plist = render(
        &service_template,
        &[
            ("__EXECUTABLE_PATH__", &app.join(SERVICE_EXECUTABLE)),
            ("__LOG_PATH__", &logs.join("remote-control.log")),
        ],
    )?;
    let helper_plist = render(
        &helper_template,
        &[
            ("__APP_PATH__", &helper),
            ("__SOCKET_PATH__", &socket),
            ("__LOG_PATH__", &logs.join("remote-control-helper.log")),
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
    let agents = home.join("Library/LaunchAgents");
    for dir in [&logs, &agents] {
        std::fs::create_dir_all(dir).map_err(write_error(dir))?;
    }
    let domain = format!("gui/{uid}");
    let mut loaded = Vec::new();
    // The helper first: the service dials it only for a viewer, but it should be there by then.
    for (label, plist) in [(HELPER_LABEL, helper_plist), (SERVICE_LABEL, service_plist)] {
        // A loaded older copy goes first; when none is loaded this fails, which is fine.
        let _ = launchctl(&["bootout", &format!("{domain}/{label}")]);
        let path = agents.join(format!("{label}.plist"));
        std::fs::write(&path, plist).map_err(write_error(&path))?;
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
/// folder, or the default `~/.conn/run`, becomes 0700; an existing custom folder is left as it is.
fn prepare_socket_dir(dir: &Path, is_default: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let existed = std::fs::symlink_metadata(dir).is_ok();
    config::create_private_dir(dir)?;
    if !existed || is_default {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, os::unix::fs::PermissionsExt as _};

    use super::*;

    const SERVICE_TEMPLATE: &str = include_str!("../resources/com.nckrtl.remote-control.plist");
    const HELPER_TEMPLATE: &str = include_str!("../macos/Resources/com.nckrtl.conn-screen.plist");

    fn fake_app(root: &Path) -> PathBuf {
        let app = root.join("Remote Control.app");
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
            std::fs::write(path, text).unwrap();
        }
        app
    }

    #[test]
    fn both_templates_render_completely() {
        let service = render(
            SERVICE_TEMPLATE,
            &[
                ("__EXECUTABLE_PATH__", Path::new("/A & B/remote-control")),
                ("__LOG_PATH__", Path::new("/l.log")),
            ],
        )
        .unwrap();
        assert!(service.contains("<string>/A &amp; B/remote-control</string>"));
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
            helper.contains("<string>com.nckrtl.conn-screen</string>"),
            "Factory's label"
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
                "bootout gui/501/com.nckrtl.conn-screen".to_owned(),
                format!(
                    "bootstrap gui/501 {}",
                    agents.join("com.nckrtl.conn-screen.plist").display()
                ),
                "bootout gui/501/com.nckrtl.remote-control".to_owned(),
                format!(
                    "bootstrap gui/501 {}",
                    agents.join("com.nckrtl.remote-control.plist").display()
                ),
            ]
        );
        let app = std::fs::canonicalize(app).unwrap();
        let helper = std::fs::read_to_string(agents.join("com.nckrtl.conn-screen.plist")).unwrap();
        assert!(helper.contains(&format!(
            "{}/Contents/MacOS/ConnScreen",
            app.join(HELPER_BUNDLE).display()
        )));
        assert!(helper.contains(&home.join(".conn/run/screen.sock").display().to_string()));
        let service =
            std::fs::read_to_string(agents.join("com.nckrtl.remote-control.plist")).unwrap();
        assert!(service.contains(&app.join(SERVICE_EXECUTABLE).display().to_string()));
        for dir in [home.join(".conn/run"), home.join(".orbit/remote-control")] {
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }
        assert!(
            !home.join(".conn/screen.json").exists(),
            "screen.json is left alone"
        );
    }

    #[test]
    fn install_refuses_something_else() {
        let root = tempfile::tempdir().unwrap();
        let err = install(root.path(), root.path(), 501, |_| Ok(true)).unwrap_err();
        assert!(err.contains("not a Remote Control.app"), "{err}");
    }
}

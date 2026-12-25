use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::sync::Arc;

use super::*;
use crate::macos::sync::MacSync;

/// macOS as a test sets it up, with a record of every question the agent asked.
#[derive(Clone, Default)]
pub(in crate::macos) struct FakeProbe {
    pub guarded: Vec<PathBuf>,
    pub cask_apps: Vec<PathBuf>,
    pub write_error: Option<i32>,
    pub automation: Option<Access>,
    pub calls: Arc<Mutex<Vec<&'static str>>>,
}

impl FakeProbe {
    fn log(&self, call: &'static str) {
        self.calls.lock().unwrap().push(call);
    }

    pub fn calls(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    pub fn sync(&self, state_dir: &str) -> Arc<MacSync> {
        Arc::new(MacSync::with_probe(state_dir, Box::new(self.clone())))
    }
}

impl Probe for FakeProbe {
    fn guarded_apps(&self) -> Vec<PathBuf> {
        self.guarded.clone()
    }

    fn write_nothing(&self, _: &Path) -> io::Result<()> {
        self.log("write");
        self.write_error
            .map_or(Ok(()), |errno| Err(io::Error::from_raw_os_error(errno)))
    }

    fn cask_apps(&self, _: &str) -> Vec<PathBuf> {
        self.cask_apps.clone()
    }

    fn automation(&self, _: Option<&str>, ask: bool) -> Result<Access, String> {
        self.log(if ask { "ask" } else { "read" });
        self.automation
            .ok_or_else(|| "System Events is not running".into())
    }
}

/// An app bundle of this account in a temporary folder.
fn bundle(dir: &Path) -> PathBuf {
    let app = dir.join("Rex Editor.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(app.join("Contents/Info.plist"), "plist").unwrap();
    app
}

fn chflags(flag: &str, path: &Path) {
    let done = Command::new("/usr/bin/chflags")
        .arg(flag)
        .arg(path)
        .status()
        .unwrap();
    assert!(done.success());
}

/// This account, which owns the test's bundle and may give files to `admin`.
fn owner() -> Writer {
    Writer {
        uid: host::effective_uid(),
        admin: true,
    }
}

/// Homebrew 7.0's output for an adoption that App Management blocked, without `sudo`.
fn denied_chgrp(app: &Path) -> String {
    let app = app.display();
    format!(
        "exited with status 1: chgrp: {app}/Contents/Info.plist: Operation not permitted\n\
         chgrp: {app}/Contents: Operation not permitted\n\
         chgrp: {app}: Operation not permitted\n\
         Error: Failure while executing; `/usr/bin/env chgrp -hR admin {app}` exited with 1. Here's the output:\n\
         chgrp: {app}/Contents/Info.plist: Operation not permitted\n"
    )
}

/// The fallback that hid the cause.
const SUDO_LINES: &str = "sudo: a terminal is required to read the password; either use the -S option to read from \
    standard input or configure an askpass helper\nsudo: a password is required\n";

#[test]
fn a_test_runs_only_on_request_and_reports_allowed_denied_or_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let app = bundle(dir.path());
    let requested = |guarded: Vec<PathBuf>, write_error| {
        let probe = FakeProbe {
            guarded,
            write_error,
            ..FakeProbe::default()
        };
        let sync = probe.sync("");
        // Startup and status reads ask macOS nothing.
        assert_eq!(sync.permissions.snapshot(), Snapshot::default());
        assert!(probe.calls().is_empty());
        let answer = sync.permissions.request(Permission::AppManagement, None);
        (
            answer.is_ok(),
            sync.permissions.snapshot().app_management,
            probe.calls(),
        )
    };
    assert_eq!(
        requested(vec![app.clone()], None),
        (true, Access::Allowed, vec!["write"])
    );
    assert_eq!(
        requested(vec![app.clone()], Some(libc::EPERM)),
        (true, Access::Denied, vec!["write"])
    );
    assert_eq!(
        requested(vec![app.clone()], Some(libc::EROFS)),
        (false, Access::Unknown, vec!["write"])
    );
    // Without a guarded app a write would prove nothing.
    assert_eq!(requested(vec![], None), (false, Access::Unknown, vec![]));
    // A locked app fails with EPERM whatever the permission is, so it is no test.
    chflags("uchg", &app);
    let locked = requested(vec![app.clone()], Some(libc::EPERM));
    chflags("nouchg", &app);
    assert_eq!(locked, (false, Access::Unknown, vec![]));
}

#[test]
fn automation_is_asked_on_request_and_an_unanswered_read_keeps_the_last_state() {
    let mut probe = FakeProbe {
        automation: Some(Access::Denied),
        ..FakeProbe::default()
    };
    let permissions =
        |probe: &FakeProbe| AppPermissions::new(Box::new(probe.clone()), watch::channel(0).0);
    let denied = permissions(&probe);
    assert_eq!(denied.refresh_automation(None).automation, Access::Denied);
    assert_eq!(probe.calls(), ["read"]);
    denied.request(Permission::Automation, None).unwrap();
    assert_eq!(probe.calls(), ["ask"]);

    probe.automation = None;
    let unanswered = permissions(&probe);
    unanswered.set(|state| state.automation = Access::Allowed);
    assert_eq!(
        unanswered.refresh_automation(None).automation,
        Access::Allowed
    );
    assert!(unanswered.request(Permission::Automation, None).is_err());

    assert_eq!(automation_access("0\n"), Ok(Access::Allowed));
    assert_eq!(automation_access("-1743\n"), Ok(Access::Denied));
    assert_eq!(automation_access("-1744\n"), Ok(Access::Denied));
    for unknown in ["-600\n", "", "-1"] {
        assert!(automation_access(unknown).is_err(), "{unknown:?}");
    }
}

#[test]
fn a_blocked_adoption_names_the_permission_and_records_it() {
    let dir = tempfile::tempdir().unwrap();
    let app = bundle(dir.path());
    let output = denied_chgrp(&app) + SUDO_LINES;
    assert_eq!(denied_app(&output, owner()), Some(app.clone()));

    // Homebrew's own finding, from an update or a removal.
    let removal = format!(
        "Error: Cannot remove '{}' because your terminal does not have App Management permissions.",
        app.display()
    );
    assert_eq!(denied_app(&removal, owner()), Some(app.clone()));

    let error = ActionError::from(WriteError::AppManagement(app));
    assert_eq!(error.code(), "tool.app_management_denied");
    for text in [
        "Rex Editor.app",
        "Orbit Agent",
        "Privacy & Security > App Management",
    ] {
        assert!(error.message().contains(text), "{error}");
    }

    let probe = FakeProbe::default();
    let sync = probe.sync("");
    let mut ui = sync.subscribe();
    let output = removal.clone();
    let blocked = sync
        .permissions
        .observe_write(Some("daemon"), "brew-cask", "acme/tap/rex", || Err(output))
        .unwrap_err();
    assert_eq!(blocked.code(), DENIED_CODE);
    assert_eq!(sync.permissions.snapshot().app_management, Access::Denied);
    assert!(ui.has_changed().unwrap(), "Orbit.app sees it at once");
    ui.mark_unchanged();
    assert_eq!(probe.calls(), ["read"], "a write never tests or prompts");
}

#[test]
fn an_ordinary_failure_is_not_a_missing_permission() {
    let dir = tempfile::tempdir().unwrap();
    let app = bundle(dir.path());
    let output = denied_chgrp(&app);

    // Another account's app, and an account that may not give files to `admin`.
    let stranger = Writer {
        uid: owner().uid + 1,
        admin: true,
    };
    assert_eq!(denied_app(&output, stranger), None);
    let outsider = Writer {
        admin: false,
        ..owner()
    };
    assert_eq!(denied_app(&output, outsider), None);
    // A locked app. `chgrp` really gives this answer for it.
    chflags("uchg", &app);
    let refused = Command::new("/usr/bin/chgrp")
        .args(["-h", "admin"])
        .arg(&app)
        .output()
        .unwrap();
    let locked = denied_app(&String::from_utf8_lossy(&refused.stderr), owner());
    chflags("nouchg", &app);
    if host::effective_uid() != 0 {
        assert!(!refused.status.success());
    }
    assert_eq!(locked, None);

    // Failures that name `sudo` or a path outside an app keep the manager's code and words.
    let sync = FakeProbe::default().sync("");
    for output in [
        SUDO_LINES.to_owned(),
        format!(
            "Error: Failure while executing; `/usr/bin/sudo -E -- /usr/sbin/installer -pkg x.pkg` exited with 1.\n{SUDO_LINES}"
        ),
        "sudo is unavailable or disabled by HOMEBREW_NO_SUDO.".to_owned(),
        "rm: /opt/homebrew/Caskroom/rex: Operation not permitted".to_owned(),
        format!(
            "chgrp: {}/Contents/gone: Operation not permitted",
            app.display()
        ),
        format!("chgrp: {}/Contents: Permission denied", app.display()),
    ] {
        let error = sync
            .permissions
            .observe_write(Some("daemon"), "brew-cask", "rex", || Err(output.clone()))
            .unwrap_err();
        assert_eq!(error, WriteError::Manager(output));
        assert_eq!(ActionError::from(error).code(), "tool.manager_failed");
    }
    assert_eq!(sync.permissions.snapshot().app_management, Access::Unknown);
}

#[test]
fn a_successful_write_proves_the_permission_only_by_changing_a_guarded_app() {
    let dir = tempfile::tempdir().unwrap();
    let app = bundle(dir.path());
    let change = || {
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o700)).unwrap();
        Ok(String::new())
    };
    let after =
        |guarded: &[PathBuf], cask_apps: &[PathBuf], write: &dyn Fn() -> Result<String, String>| {
            std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
            let sync = FakeProbe {
                guarded: guarded.to_vec(),
                cask_apps: cask_apps.to_vec(),
                ..FakeProbe::default()
            }
            .sync("");
            sync.permissions
                .observe_write(Some("daemon"), "brew-cask", "rex", write)
                .unwrap();
            sync.permissions.snapshot().app_management
        };
    let rex = std::slice::from_ref(&app);
    assert_eq!(after(rex, rex, &change), Access::Allowed);
    assert_eq!(after(rex, rex, &|| Ok(String::new())), Access::Unknown);
    assert_eq!(after(&[], rex, &change), Access::Unknown);
    assert_eq!(after(rex, &[], &change), Access::Unknown);
}

#[test]
fn the_automation_question_runs_as_the_user_in_their_session() {
    let argv = automation_argv(Some(501), true);
    assert_eq!(
        argv[..9],
        [
            "/bin/launchctl",
            "asuser",
            "501",
            "/usr/bin/sudo",
            "-n",
            "-H",
            "-u",
            "#501",
            "--"
        ]
    );
    assert_eq!(argv.last().unwrap(), "ask");
    let read = automation_argv(None, false);
    assert_eq!(read[0], "/usr/bin/osascript");
    assert_eq!(read.last().unwrap(), "read");
}

/// Opt-in, on a Mac: the real test leaves another developer's running app exactly as it was.
#[test]
#[ignore = "touches a real installed app"]
fn the_real_test_changes_nothing() {
    let app = PathBuf::from(std::env::var("ORBIT_TEST_GUARDED_APP").unwrap());
    let facts = || {
        let meta = app.symlink_metadata().unwrap();
        (
            meta.st_uid(),
            meta.st_gid(),
            meta.st_mode(),
            meta.st_mtime(),
        )
    };
    let before = facts();
    println!("guarded apps: {:?}", SystemProbe.guarded_apps());
    println!("write: {:?}", SystemProbe.write_nothing(&app));
    println!("automation: {:?}", SystemProbe.automation(None, false));
    assert_eq!(facts(), before);
}

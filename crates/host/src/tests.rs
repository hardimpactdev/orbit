use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use serde_json::json;

use super::*;

pub(super) fn unit_changes(system: &impl System, input: &UnitEnsure) -> Result<u32, Failure> {
    unit_ensure(system, input).map(|response| response.count)
}

use super::probe_tests::probe_fixture as probe;

/// An observer run before a scripted command answers, to inspect on-disk state while it runs.
type OnRun = Box<dyn Fn(&[String])>;

/// A scratch root with recorded commands and scripted answers.
struct Fake {
    root: tempfile::TempDir,
    fail: RefCell<Vec<&'static str>>,
    /// The error a scripted failure returns. `None` keeps the short default.
    fail_detail: RefCell<Option<String>>,
    answers: RefCell<Vec<(&'static str, String)>>,
    ran: RefCell<Vec<Vec<String>>>,
    /// The test unit: enabled, running; `None` when systemd cannot be read.
    unit: RefCell<Option<(bool, bool)>>,
    /// An `ActiveState` systemd reports instead, such as a unit stuck `activating`.
    transition: RefCell<Option<&'static str>>,
    /// How many reads after a start or stop still report the previous activity, as a queued `--no-block` job does.
    lag: std::cell::Cell<u32>,
    /// The reads left that report the previous activity.
    queued: std::cell::Cell<u32>,
    /// A program whose run stops the action, as a crash would.
    stop: RefCell<Option<&'static str>>,
    /// A program after whose run a folder turns read-only, so the next write in it fails.
    seal: RefCell<Option<(&'static str, std::path::PathBuf)>>,
    /// Whether user and group lookups fail, as with no NSS, and the folders synced.
    lookups_down: std::cell::Cell<bool>,
    synced: RefCell<Vec<std::path::PathBuf>>,
    /// An observer run before a command answers.
    on_run: RefCell<Option<OnRun>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            fail: RefCell::default(),
            fail_detail: RefCell::default(),
            answers: RefCell::default(),
            ran: RefCell::default(),
            unit: RefCell::new(Some((true, true))),
            transition: RefCell::default(),
            lag: std::cell::Cell::default(),
            queued: std::cell::Cell::default(),
            stop: RefCell::default(),
            seal: RefCell::default(),
            lookups_down: std::cell::Cell::default(),
            synced: RefCell::default(),
            on_run: RefCell::default(),
        }
    }

    fn write(&self, path: &str, content: &[u8]) {
        let dest = self.path(path);
        fs::create_dir_all(dest.parent().expect("a parent")).expect("parent folder");
        fs::write(&dest, content).expect("write");
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o640)).expect("mode");
    }

    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.path(path)).expect("read")
    }

    /// Turns the sealed folder read-only once its program runs.
    fn seal_after(&self, argv: &[String]) {
        if let Some((_, folder)) = self
            .seal
            .borrow()
            .as_ref()
            .filter(|(program, _)| argv.iter().any(|arg| arg == program))
        {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).expect("seal");
        }
    }

    fn ran(&self, program: &str) -> usize {
        self.ran
            .borrow()
            .iter()
            .filter(|argv| argv.iter().any(|arg| arg == program))
            .count()
    }
}

/// The test's own user and group: it owns its scratch files.
fn me() -> (u32, u32) {
    let own = tempfile::tempfile()
        .expect("a file")
        .metadata()
        .expect("meta");
    (own.uid(), own.gid())
}

impl System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "a scripted stop stands for a crash of the executor"
    )]
    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        if let Some(observe) = self.on_run.borrow().as_ref() {
            observe(argv);
        }
        assert!(
            !self
                .stop
                .borrow()
                .is_some_and(|program| argv.iter().any(|arg| arg == program)),
            "the executor stopped"
        );
        self.seal_after(argv);
        if self
            .fail
            .borrow()
            .iter()
            .any(|program| argv.iter().any(|arg| arg == program))
        {
            return Err(self
                .fail_detail
                .borrow()
                .clone()
                .unwrap_or_else(|| "scripted failure".to_owned()));
        }
        if let Some((_, out)) = self
            .answers
            .borrow()
            .iter()
            .find(|(program, _)| argv.iter().any(|arg| arg == program))
        {
            return Ok(out.clone());
        }
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        match words.iter().find(|arg| {
            arg.starts_with('/')
                && (arg.ends_with("systemctl")
                    || arg.ends_with("update-ca-certificates")
                    || arg.ends_with("openssl"))
        }) {
            Some(&"/usr/bin/systemctl") => {
                let mut unit = self.unit.borrow_mut();
                let Some((enabled, running)) = unit.as_mut() else {
                    return Err("Failed to connect to bus".to_owned());
                };
                let shown = if words[1] == "show" && self.queued.get() > 0 {
                    self.queued.set(self.queued.get() - 1);
                    !*running
                } else {
                    *running
                };
                let active =
                    self.transition
                        .borrow()
                        .unwrap_or(if shown { "active" } else { "inactive" });
                match words[1] {
                    "show" => Ok(format!(
                        "LoadState=loaded\nActiveState={active}\nUnitFileState={}\n",
                        if *enabled { "enabled" } else { "disabled" }
                    )),
                    "enable" => {
                        *enabled = true;
                        Ok(String::new())
                    }
                    "disable" => {
                        *enabled = false;
                        Ok(String::new())
                    }
                    "start" => {
                        *running = true;
                        self.queued.set(self.lag.get());
                        Ok(String::new())
                    }
                    "stop" => {
                        *running = false;
                        self.queued.set(self.lag.get());
                        Ok(String::new())
                    }
                    _ => Ok(String::new()),
                }
            }
            Some(&"/usr/bin/openssl") => {
                let file = words.last().expect("a file");
                let file = if file.starts_with(&*self.root().to_string_lossy()) {
                    Path::new(file).to_path_buf()
                } else {
                    self.path(file)
                };
                // `verify -CAfile <bundle> <file>`: trusted when the bundle holds the file's certificate.
                if words.contains(&"verify") {
                    let squash = |bytes: Vec<u8>| {
                        String::from_utf8_lossy(&bytes)
                            .split_whitespace()
                            .collect::<String>()
                            .replace("-----BEGINCERTIFICATE-----", "")
                            .replace("-----ENDCERTIFICATE-----", "")
                    };
                    let held = squash(fs::read(&file).unwrap_or_default());
                    let named = words[words
                        .iter()
                        .position(|arg| *arg == "-CAfile")
                        .expect("-CAfile")
                        + 1];
                    let bundle = squash(fs::read(named).unwrap_or_default());
                    return if !held.is_empty() && bundle.contains(&held) {
                        Ok(format!("{}: OK\n", file.display()))
                    } else {
                        Err(format!("error 20 at 0 depth lookup: unable to get local issuer certificate\nerror {}: verification failed", file.display()))
                    };
                }
                match fs::read(file) {
                    Ok(bytes) if bytes.starts_with(b"-----BEGIN CERTIFICATE-----") => {
                        Ok(format!("{}\n", &sha256(&bytes)[..8]))
                    }
                    _ => Err("unable to load certificate".to_owned()),
                }
            }
            Some(&"/usr/sbin/update-ca-certificates") => {
                // Name links `<stem>.pem`, subject-hash links `<hash>.0` (the fake hash is the content's), and the bundle built
                // from every name link. `--fresh` drops every link first.
                let store = self.path("/usr/local/share/ca-certificates");
                let links = self.path("/etc/ssl/certs");
                fs::create_dir_all(&links).expect("links");
                for link in fs::read_dir(&links).expect("links") {
                    let link = link.expect("link").path();
                    let is_link =
                        fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink());
                    if is_link && (words.contains(&"--fresh") || fs::metadata(&link).is_err()) {
                        fs::remove_file(&link).expect("stale link");
                    }
                }
                let mut bundle = Vec::new();
                let mut certs: Vec<_> = fs::read_dir(&store)
                    .expect("store")
                    .map(|cert| cert.expect("cert").path())
                    .collect();
                certs.sort();
                for cert in certs {
                    let name = cert
                        .file_name()
                        .expect("name")
                        .to_string_lossy()
                        .into_owned();
                    if let Some(stem) = name
                        .strip_suffix(".crt")
                        .filter(|stem| !stem.starts_with('.'))
                    {
                        let bytes = fs::read(&cert).expect("cert");
                        let link = links.join(format!("{stem}.pem"));
                        if fs::symlink_metadata(&link).is_err() {
                            std::os::unix::fs::symlink(&cert, &link).expect("link");
                        }
                        let hashed = links.join(format!("{}.0", &sha256(&bytes)[..8]));
                        if fs::symlink_metadata(&hashed).is_err() {
                            std::os::unix::fs::symlink(&link, &hashed).expect("hash link");
                        }
                        bundle.extend_from_slice(&bytes);
                    }
                }
                fs::write(links.join("ca-certificates.crt"), bundle).expect("bundle");
                Ok(String::new())
            }
            _ => Ok(String::new()),
        }
    }

    fn status_input(
        &self,
        seconds: u32,
        argv: &[String],
        _stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        Ok(self
            .run(seconds, argv)
            .map_or((Some(22), Vec::new()), |out| (Some(0), out.into_bytes())))
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        if self.lookups_down.get() {
            return Err("lookups unavailable".to_owned());
        }
        Ok(match name {
            "ghost" => return Err("no user ghost".to_owned()),
            "web" => WEB,
            "other" => OTHER_USER,
            _ => me().0,
        })
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        if self.lookups_down.get() {
            return Err("lookups unavailable".to_owned());
        }
        match name {
            "ghost" => Err("no group ghost".to_owned()),
            "team" => Ok(TEAM),
            _ => Ok(me().1),
        }
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.run(seconds, argv)
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), argv)
    }

    fn root_ids(&self) -> (u32, u32) {
        me()
    }

    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        self.synced.borrow_mut().push(path.to_path_buf());
        fs::File::open(path)?.sync_all()
    }
}

fn owner(mode: &str) -> Owner {
    Owner {
        user: "someone".into(),
        group: "someone".into(),
        mode: mode.into(),
    }
}

#[test]
fn file_ensure_places_a_file_and_repeats_without_change() {
    let fake = Fake::new();
    let content = b"hello\n\0\xff";
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let file = |mode| FileEnsure::File {
        path: "/srv/a.txt".into(),
        content,
        owner: owner(mode),
    };
    assert_eq!(file_ensure(&fake, file("0644")), Ok(Changes { count: 1 }));
    assert_eq!(file_ensure(&fake, file("0644")), Ok(Changes { count: 0 }));
    let before = fs::metadata(fake.path("/srv/a.txt")).expect("file").ino();
    assert_eq!(file_ensure(&fake, file("0600")), Ok(Changes { count: 1 }));
    let after = fs::metadata(fake.path("/srv/a.txt")).expect("file");
    assert_eq!(after.mode() & 0o7777, 0o600);
    assert_eq!(after.ino(), before, "a mode change keeps the file");
    assert_eq!(fake.read("/srv/a.txt"), content);
}

#[test]
fn file_ensure_replaces_a_symlink_with_a_file() {
    let fake = Fake::new();
    fake.write("/srv/target", b"keep\n");
    std::os::unix::fs::symlink("target", fake.path("/srv/link")).expect("link");
    let response = file_ensure(
        &fake,
        FileEnsure::File {
            path: "/srv/link".into(),
            content: b"new\n",
            owner: owner("0600"),
        },
    )
    .expect("replace link");
    assert!(response.changed());
    assert_eq!(fake.read("/srv/link"), b"new\n");
    assert_eq!(fake.read("/srv/target"), b"keep\n");
}

#[test]
fn file_ensure_converges_links_folders_and_absence() {
    let fake = Fake::new();
    let folder = || FileEnsure::Directory {
        path: "/srv/d/e".into(),
        owner: owner("0750"),
    };
    assert!(file_ensure(&fake, folder()).expect("folder").changed());
    assert_eq!(file_ensure(&fake, folder()), Ok(Changes { count: 0 }));
    let link = || FileEnsure::Link {
        path: "/srv/d/current".into(),
        target: "e".into(),
        user: "u".into(),
        group: "g".into(),
    };
    assert_eq!(file_ensure(&fake, link()), Ok(Changes { count: 1 }));
    assert_eq!(file_ensure(&fake, link()), Ok(Changes { count: 0 }));
    let absent = |path: &str| FileEnsure::Absent {
        path: path.into(),
        recursive: true,
    };
    assert_eq!(
        file_ensure(&fake, absent("/srv/d")),
        Ok(Changes { count: 1 })
    );
    assert_eq!(
        file_ensure(&fake, absent("/srv/d")),
        Ok(Changes { count: 0 })
    );
    assert_eq!(
        file_ensure(&fake, absent("/srv/../etc"))
            .expect_err("dots")
            .code,
        "host.input_invalid"
    );
}

#[test]
fn read_file_source_accepts_only_regular_files() {
    let fake = Fake::new();
    fake.write("/srv/source", b"copy\0\xff");
    std::os::unix::fs::symlink("source", fake.path("/srv/link")).expect("link");
    let read = |path| read_file_source(fake.path(path).to_str().expect("test path"));
    assert_eq!(read("/srv/source").expect("read source"), b"copy\0\xff");
    for (path, code) in [
        ("/srv/missing", "file.source_missing"),
        ("/srv/link", "file.source_link"),
        ("/srv", "file.source_not_file"),
    ] {
        assert_eq!(read(path).expect_err(path).code, code);
    }
}

#[test]
fn unit_ensure_changes_only_what_differs() {
    let fake = Fake::new();
    let input = UnitEnsure {
        unit: "web.service".into(),
        enabled: true,
        state: UnitState::Running,
        budget_ms: 1000,
    };
    assert_eq!(unit_changes(&fake, &input), Ok(0));
    assert_eq!(fake.ran("start") + fake.ran("enable"), 0);
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: false,
                state: UnitState::Stopped,
                budget_ms: 1000
            }
        ),
        Ok(2)
    );
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "--now.service".into(),
                enabled: true,
                state: UnitState::Running,
                budget_ms: 1000
            }
        )
        .expect_err("flag")
        .code,
        "host.input_invalid"
    );
}

#[test]
fn unit_ensure_fails_when_systemd_cannot_be_read() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = None;
    // An unread unit is no stopped unit (review counterexample: a read error passed as disabled and stopped).
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: false,
                state: UnitState::Stopped,
                budget_ms: 1000
            }
        )
        .expect_err("unread")
        .code,
        "unit.ensure_failed"
    );
}

#[test]
fn file_ensure_never_changes_a_folder_through_a_link() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/real")).expect("folder");
    fs::set_permissions(fake.path("/srv/real"), fs::Permissions::from_mode(0o755)).expect("mode");
    std::os::unix::fs::symlink(fake.path("/srv/real"), fake.path("/srv/link")).expect("link");
    let folder = FileEnsure::Directory {
        path: "/srv/link".into(),
        owner: owner("0700"),
    };
    assert_eq!(
        file_ensure(&fake, folder).expect_err("a link").code,
        "file.ensure_failed"
    );
    assert_eq!(
        fs::metadata(fake.path("/srv/real")).expect("real").mode() & 0o7777,
        0o755,
        "the folder behind the link keeps its mode"
    );
}

#[test]
fn probe_passes_the_url_literally_and_refuses_an_answer_after_its_budget() {
    let fake = Fake::new();
    fake.answers
        .borrow_mut()
        .push(("/usr/bin/curl", "200".to_owned()));
    assert_eq!(
        probe(
            &fake,
            &json!({"url": "http://127.0.0.1/{a,b}", "budget_ms": 600})
        ),
        Ok(())
    );
    assert!(fake
        .ran
        .borrow()
        .iter()
        .all(|argv| argv.contains(&"--globoff".to_owned())));
    let late = Late {
        fake,
        reads: RefCell::new(0),
    };
    assert_eq!(
        probe(
            &late,
            &json!({"url": "http://127.0.0.1/", "budget_ms": 600})
        )
        .expect_err("late")
        .code,
        "http.probe_unmet"
    );
}

/// A system whose clock jumps past any budget during the first read.
struct Late {
    fake: Fake,
    reads: RefCell<u32>,
}

impl System for Late {
    fn root(&self) -> &Path {
        self.fake.root()
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        *self.reads.borrow_mut() += 1;
        self.fake.run(seconds, argv)
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.fake.change(seconds, argv)
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), argv)
    }

    fn status_input(
        &self,
        seconds: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        *self.reads.borrow_mut() += 1;
        self.fake.status_input(seconds, argv, stdin)
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
            + std::time::Duration::from_secs(u64::from(*self.reads.borrow()) * 3600)
    }
}

#[test]
fn unit_ensure_never_counts_a_transitional_state_as_the_one_asked_for() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, false));
    // Review counterexample: a notify service stuck `activating` reported running.
    *fake.transition.borrow_mut() = Some("activating");
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Running,
                budget_ms: 1000
            }
        )
        .expect_err("still activating")
        .code,
        "unit.ensure_failed"
    );
    *fake.transition.borrow_mut() = Some("deactivating");
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Stopped,
                budget_ms: 1000
            }
        )
        .expect_err("still deactivating")
        .code,
        "unit.ensure_failed"
    );
}

#[test]
fn unit_ensure_keeps_its_budget_across_the_whole_action() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, true));
    // Review counterexample: a 20 ms budget is below what a bounded systemctl call can keep.
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Stopped,
                budget_ms: 20
            }
        )
        .expect_err("below the floor")
        .code,
        "host.input_invalid"
    );
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Stopped,
                budget_ms: 1000
            }
        ),
        Ok(1)
    );
    assert!(
        fake.ran
            .borrow()
            .iter()
            .any(|argv| argv
                == &strings(&["/usr/bin/systemctl", "stop", "--no-block", "web.service"])),
        "systemctl never waits past the budget"
    );
}

#[test]
fn file_read_answers_absent_only_for_a_missing_path() {
    let fake = Fake::new();
    assert_eq!(
        file_read(&fake, &read_path("/etc/gone.conf")).expect("absent"),
        Read::Absent
    );
    for path in [
        "etc/app.conf",
        "/etc/./app.conf",
        "/etc/../app.conf",
        "/",
        "/etc/",
    ] {
        assert_eq!(
            file_read(&fake, &read_path(path)).expect_err(path).code,
            "host.input_invalid",
            "{path}"
        );
    }
}

#[test]
fn file_read_answers_a_files_digest_owner_and_mode_and_a_repeat_answers_the_same() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    fs::set_permissions(
        fake.path("/etc/app.conf"),
        fs::Permissions::from_mode(0o4640),
    )
    .expect("mode");
    let (uid, gid) = me();
    let expected = Read::Present {
        kind: "file",
        sha256: Some(sha256(b"listen = 9000\n")),
        uid,
        gid,
        mode: "4640".to_owned(),
        content: None,
        size: None,
    };
    let first = file_read(&fake, &read_path("/etc/app.conf")).expect("read");
    assert_eq!(first, expected);
    assert_eq!(
        file_read(&fake, &read_path("/etc/app.conf")).expect("repeat"),
        first
    );
    // It changes nothing, and the answer names no content.
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
    assert_eq!(
        fs::metadata(fake.path("/etc/app.conf"))
            .expect("meta")
            .mode()
            & 0o7777,
        0o4640
    );
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_reports_a_link_and_a_folder_as_themselves() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink(fake.path("/etc/app.conf"), fake.path("/etc/link.conf"))
        .expect("link");
    std::os::unix::fs::symlink(fake.path("/etc/gone.conf"), fake.path("/etc/dangling.conf"))
        .expect("dangling link");
    let (uid, gid) = me();
    for path in ["/etc/link.conf", "/etc/dangling.conf"] {
        // The link itself, never the file it names: no digest, and the link's own mode.
        assert_eq!(
            file_read(&fake, &read_path(path)).expect(path),
            Read::Present {
                kind: "symlink",
                sha256: None,
                uid,
                gid,
                mode: "0777".to_owned(),
                content: None,
                size: None,
            },
            "{path}"
        );
    }
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o2750)).expect("mode");
    assert_eq!(
        file_read(&fake, &read_path("/srv/site")).expect("folder"),
        Read::Present {
            kind: "directory",
            sha256: None,
            uid,
            gid,
            mode: "2750".to_owned(),
            content: None,
            size: None,
        }
    );
}

#[test]
fn file_read_fails_a_read_error_and_never_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // A plain file where a folder must be is a read error, also for root.
    assert_eq!(
        file_read(&fake, &read_path("/etc/app.conf/child"))
            .expect_err("not a folder")
            .code,
        "file.read_failed"
    );
    fs::set_permissions(
        fake.path("/etc/app.conf"),
        fs::Permissions::from_mode(0o000),
    )
    .expect("seal file");
    let unreadable_file = file_read(&fake, &read_path("/etc/app.conf"));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o000)).expect("seal folder");
    let unreadable_folder = file_read(&fake, &read_path("/etc/app.conf"));
    let behind_folder = file_read(&fake, &read_path("/etc/gone.conf"));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root reads any file and enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(
            unreadable_file.expect_err("unreadable file").code,
            "file.read_failed"
        );
        assert_eq!(
            unreadable_folder.expect_err("unreadable folder").code,
            "file.read_failed"
        );
        assert_eq!(
            behind_folder
                .expect_err("a missing file behind a sealed folder is unknown")
                .code,
            "file.read_failed"
        );
    }
}

#[test]
fn file_read_leaves_the_access_time_as_it_was() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // An access time older than the change time, so relatime would update it on a plain read.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
    fs::File::options()
        .write(true)
        .open(fake.path("/etc/app.conf"))
        .expect("open")
        .set_times(fs::FileTimes::new().set_accessed(old))
        .expect("old atime");
    let before = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!(before.atime(), 946_684_800);
    assert!(matches!(
        file_read(&fake, &read_path("/etc/app.conf")).expect("read"),
        Read::Present { kind: "file", .. }
    ));
    let after = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!(
        (after.atime(), after.atime_nsec()),
        (before.atime(), before.atime_nsec()),
        "the read wrote the access time"
    );
    assert_eq!(
        (after.mtime(), after.mtime_nsec()),
        (before.mtime(), before.mtime_nsec())
    );
}

/// A file's bytes that no text encoding reads, of `length` bytes.
fn noise(length: usize, seed: u8) -> Vec<u8> {
    (0..length)
        .map(|at| u8::try_from((at * 131 + at / 251) % 256).expect("a byte") ^ seed)
        .collect()
}

#[test]
fn file_read_content_of_anything_but_a_plain_file_fails_and_a_missing_file_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink(fake.path("/etc/app.conf"), fake.path("/etc/link.conf"))
        .expect("link");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(fake.path("/etc/pipe"))
            .status()
            .expect("mkfifo")
            .success(),
        "mkfifo"
    );
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    let range = ReadRange {
        offset: 0,
        length: 32_768,
    };
    for path in ["/etc/link.conf", "/etc/pipe", "/srv/site"] {
        assert_eq!(
            file_read(
                &fake,
                &FileRead {
                    content: Some(range),
                    ..read_path(path)
                }
            )
            .expect_err(path)
            .code,
            "file.read_failed",
            "{path}"
        );
        // Without content each still answers what it is.
        assert!(
            matches!(
                file_read(&fake, &read_path(path)).expect(path),
                Read::Present {
                    sha256: None,
                    content: None,
                    size: None,
                    ..
                }
            ),
            "{path}"
        );
    }
    assert_eq!(
        file_read(
            &fake,
            &FileRead {
                content: Some(range),
                ..read_path("/etc/gone.conf")
            }
        )
        .expect("absent"),
        Read::Absent
    );
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
}

#[test]
fn file_read_refuses_a_content_length_outside_one_to_32_kib() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    for length in [1, 32_768] {
        assert!(file_read(&fake, &read_range("/etc/app.conf", 0, length)).is_ok());
    }
    for (path, length) in [
        ("/etc/app.conf", 0),
        ("/etc/app.conf", 32_769),
        ("/etc/gone.conf", 0),
    ] {
        assert_eq!(
            file_read(&fake, &read_range(path, 0, length))
                .expect_err("refused")
                .code,
            "host.input_invalid",
            "{path}, {length} bytes"
        );
    }
}

fn read_path(path: &str) -> FileRead {
    FileRead {
        path: path.into(),
        content: None,
    }
}

fn read_range(path: &str, offset: u64, length: u32) -> FileRead {
    FileRead {
        content: Some(ReadRange { offset, length }),
        ..read_path(path)
    }
}

const WEB: u32 = 40_001;
const OTHER_USER: u32 = 40_002;
const TEAM: u32 = 40_003;

/// The bytes of a `content` answer, and the answer's digest and size.
fn range_of(read: &Read) -> (Vec<u8>, String, u64) {
    let Read::Present {
        kind: "file",
        sha256: Some(sha256),
        content: Some(content),
        size: Some(size),
        ..
    } = read
    else {
        panic!("a range: {read:?}")
    };
    (content.bytes.clone(), sha256.clone(), *size)
}

#[test]
fn file_read_answers_a_large_file_in_ranges_that_join_to_its_one_digest() {
    let fake = Fake::new();
    // beast's Caddyfile is 164,319 bytes: six ranges of 32 KiB, the last 479 bytes.
    let file = noise(164_319, 0);
    fake.write("/etc/caddy/Caddyfile", &file);
    let mut joined = Vec::new();
    for at in 0..6u64 {
        let read = file_read(
            &fake,
            &read_range("/etc/caddy/Caddyfile", at * 32_768, 32_768),
        )
        .expect("range");
        let (bytes, digest, size) = range_of(&read);
        assert_eq!(
            (digest.as_str(), size),
            (sha256(&file).as_str(), 164_319),
            "range {at}: the whole file's digest and length"
        );
        let Read::Present {
            content: Some(content),
            ..
        } = &read
        else {
            unreachable!()
        };
        assert_eq!(content.offset, at * 32_768);
        assert_eq!(bytes.len(), if at == 5 { 479 } else { 32_768 });
        joined.extend(bytes);
    }
    assert_eq!(joined, file, "the ranges join to the file");
    assert_eq!(
        fake.read("/etc/caddy/Caddyfile"),
        file,
        "it changes nothing"
    );
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_answers_fewer_bytes_at_the_end_of_a_file_and_none_at_or_past_it() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    fake.write("/etc/empty.conf", b"");
    let read = |path: &str, offset: u64, length: u32| {
        range_of(&file_read(&fake, &read_range(path, offset, length)).expect("range"))
    };
    let digest = sha256(b"listen = 9000\n");
    assert_eq!(
        read("/etc/app.conf", 0, 32_768),
        (b"listen = 9000\n".to_vec(), digest.clone(), 14)
    );
    assert_eq!(
        read("/etc/app.conf", 9, 100),
        (b"9000\n".to_vec(), digest.clone(), 14),
        "fewer at the end"
    );
    assert_eq!(
        read("/etc/app.conf", 9, 2),
        (b"90".to_vec(), digest.clone(), 14),
        "inside the file"
    );
    for offset in [14, 15, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            read("/etc/app.conf", offset, 32_768),
            (Vec::new(), digest.clone(), 14),
            "offset {offset}"
        );
    }
    assert_eq!(read("/etc/empty.conf", 0, 1), (Vec::new(), sha256(b""), 0));
}

#[test]
fn file_read_ranges_of_a_file_rewritten_between_them_answer_different_digests() {
    let fake = Fake::new();
    let before = noise(65_536, 0);
    fake.write("/etc/caddy/Caddyfile", &before);
    let range = |offset: u64| read_range("/etc/caddy/Caddyfile", offset, 32_768);
    let (_, first, _) = range_of(&file_read(&fake, &range(0)).expect("first range"));
    // The same length, written in place through the same inode, as a writer that truncates and writes would.
    let after = noise(65_536, 0x5a);
    fs::write(fake.path("/etc/caddy/Caddyfile"), &after).expect("rewrite in place");
    let (bytes, second, size) = range_of(&file_read(&fake, &range(32_768)).expect("second range"));
    assert_eq!((first.as_str(), size), (sha256(&before).as_str(), 65_536));
    assert_eq!(
        second,
        sha256(&after),
        "the second range carries the new file's digest"
    );
    assert_ne!(
        first, second,
        "a join of the two ranges fails its digest check"
    );
    assert_eq!(
        bytes,
        after[32_768..],
        "each range comes from the file its digest names"
    );
    // Replaced by a rename, a new inode, the next range also names the new file's digest.
    fake.write("/etc/caddy/Caddyfile.new", &before);
    fs::rename(
        fake.path("/etc/caddy/Caddyfile.new"),
        fake.path("/etc/caddy/Caddyfile"),
    )
    .expect("replace");
    assert_eq!(
        range_of(&file_read(&fake, &range(32_768)).expect("third range")).1,
        sha256(&before)
    );
}

#[test]
fn the_node_runs_a_change_command_in_a_clean_environment() {
    let system = NodeSystem::new();
    let env = system
        .change(10, &strings(&["/usr/bin/env"]))
        .expect("env runs");
    assert_eq!(env, "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n");
}

#[test]
fn unit_ensure_waits_for_a_queued_start_or_stop_to_run() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, false));
    fake.lag.set(3);
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Running,
                budget_ms: 5000
            }
        ),
        Ok(1)
    );
    assert_eq!(
        unit_changes(
            &fake,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Stopped,
                budget_ms: 5000
            }
        ),
        Ok(1)
    );
}

#[test]
fn exec_passes_stdin_and_keeps_the_exit_code() {
    let exit = NodeSystem::new()
        .exec(5, &strings(&["/usr/bin/cat"]), Some(b"secret-free input"))
        .expect("cat runs");
    assert!(exit.success());
    assert_eq!(exit.stdout(), "secret-free input");
    let exit = NodeSystem::new()
        .exec(5, &strings(&["/usr/bin/false"]), None)
        .expect("false runs");
    assert_eq!(exit.code, Some(1));
}

#[test]
fn exec_hands_the_command_only_a_fixed_path() {
    let exit = NodeSystem::new()
        .exec(5, &strings(&["/usr/bin/env"]), None)
        .expect("env runs");
    assert_eq!(exit.stdout(), format!("PATH={CLEAN_PATH}\n"));
}

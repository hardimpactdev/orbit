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
    /// A program whose run stops the action, as a crash would.
    stop: RefCell<Option<&'static str>>,
    /// A program after whose run a folder turns read-only, so the next write in it fails.
    seal: RefCell<Option<(&'static str, std::path::PathBuf)>>,
    /// Whether user and group lookups fail, as with no NSS.
    lookups_down: std::cell::Cell<bool>,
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
            stop: RefCell::default(),
            seal: RefCell::default(),
            lookups_down: std::cell::Cell::default(),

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
                let active = self.transition.borrow().unwrap_or(if *running {
                    "active"
                } else {
                    "inactive"
                });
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
                        Ok(String::new())
                    }
                    "stop" => {
                        *running = false;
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

    fn run_for(&self, _limit: std::time::Duration, argv: &[String]) -> Result<Exit, String> {
        Ok(match self.run(0, argv) {
            Ok(stdout) => Exit {
                code: Some(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            },
            Err(stderr) => Exit {
                code: Some(1),
                stdout: Vec::new(),
                stderr: stderr.into_bytes(),
            },
        })
    }

    fn run_clean(&self, limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        self.run(u32::try_from(limit.as_secs()).unwrap_or(u32::MAX), argv)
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
fn file_and_lock_opens_refuse_a_symlink_with_eloop() {
    let fake = Fake::new();
    fake.write("/srv/target", b"keep");
    let link = fake.path("/srv/link");
    std::os::unix::fs::symlink("target", &link).expect("link");

    let ids = owner("0600").ids(&fake, "test").expect("owner");
    let read = crate::fs::read(&link).expect_err("read link");
    assert_eq!(read.raw_os_error(), Some(libc::ELOOP));
    let ensure = crate::fs::ensure(&link, b"new", ids).expect_err("ensure link");
    assert_eq!(ensure.raw_os_error(), Some(libc::ELOOP));
    let lock =
        lock_exclusive(&fake, "/srv/link", std::time::Duration::ZERO).expect_err("lock link");
    assert_eq!(lock.code, "host.lock_invalid");
    assert_eq!(
        lock.detail,
        std::io::Error::from_raw_os_error(libc::ELOOP).to_string()
    );
    assert_eq!(
        fs::read_link(link).expect("link remains"),
        Path::new("target")
    );
    assert_eq!(fake.read("/srv/target"), b"keep");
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
fn unit_ensure_rejects_a_budget_below_the_floor() {
    let fake = Fake::new();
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
}

const WEB: u32 = 40_001;
const OTHER_USER: u32 = 40_002;
const TEAM: u32 = 40_003;

#[test]
fn the_node_runs_a_change_command_in_a_clean_environment() {
    let system = NodeSystem::new();
    let env = system
        .change(10, &strings(&["/usr/bin/env"]))
        .expect("env runs");
    assert_eq!(env, "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n");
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

#[test]
fn a_command_past_its_limit_answers_124_and_its_group_is_gone() {
    let started = std::time::Instant::now();
    let exit = NodeSystem::new()
        .run_for(
            std::time::Duration::from_millis(300),
            &strings(&["/bin/sh", "-c", "sleep 60 & echo $!; wait"]),
        )
        .expect("sh runs");
    assert_eq!(exit.code, Some(TIMED_OUT));
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let grandchild: i32 = exit.stdout().trim().parse().expect("a pid");
    let gone = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(20));
        // SAFETY: signal 0 only checks that the process exists.
        let alive = unsafe { libc::kill(grandchild, 0) };
        alive != 0
    });
    assert!(gone, "the grandchild outlived the limit");
}

#[test]
fn a_missing_command_answers_127_as_timeout_did() {
    let exit = NodeSystem::new()
        .exec(5, &strings(&["/nonexistent/orbit-host-test"]), None)
        .expect("a missing command is an exit, not an error");
    assert_eq!(exit.code, Some(NOT_FOUND));
    let error = NodeSystem::new()
        .run(5, &strings(&["/nonexistent/orbit-host-test"]))
        .expect_err("a missing command fails");
    assert!(error.contains("cannot run"), "{error}");
}

#[test]
fn output_past_the_limit_fails_the_call() {
    let error = NodeSystem::new()
        .run_for(
            std::time::Duration::from_secs(30),
            &strings(&["/usr/bin/head", "-c", "17000000", "/dev/zero"]),
        )
        .expect_err("over the limit");
    assert!(error.contains("output limit"), "{error}");
}

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use serde_json::json;

use super::*;

/// What a command answers: its exit code, `None` for a signal, and its output bytes.
type Answer = (Option<i32>, Vec<u8>);

/// An observer run before a scripted command answers, to inspect on-disk state while it runs.
type OnRun = Box<dyn Fn(&[String])>;

/// A scratch root: every user and group is the test's own, blobs live in a map, and commands are recorded and answered
/// by the first rule whose program they run.
struct Fake {
    root: tempfile::TempDir,
    blobs: BTreeMap<String, Vec<u8>>,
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
    /// A destination and a file that it becomes a hard link to on the next user lookup, which a primitive makes between
    /// reading its input and changing the destination.
    relink: RefCell<Option<(std::path::PathBuf, std::path::PathBuf)>>,
    /// What `getent -- <database> <key>` answers, by `<database> <key>`: its exit code and output bytes. A key it does not hold
    /// exits 2.
    getent: RefCell<BTreeMap<String, Answer>>,
    /// Whether user and group lookups fail, as with no NSS, and the folders synced.
    lookups_down: std::cell::Cell<bool>,
    synced: RefCell<Vec<std::path::PathBuf>>,
    /// The groups the test's own account is in instead of its group, for an owner guard.
    own_groups: RefCell<Option<Vec<u32>>>,
    /// An observer run before a command answers.
    on_run: RefCell<Option<OnRun>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            blobs: BTreeMap::new(),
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
            relink: RefCell::default(),
            getent: RefCell::default(),
            lookups_down: std::cell::Cell::default(),
            synced: RefCell::default(),
            own_groups: RefCell::default(),
            on_run: RefCell::default(),
        }
    }

    fn put(&mut self, content: &[u8]) -> serde_json::Value {
        let digest = sha256(content);
        self.blobs.insert(digest.clone(), content.to_vec());
        json!({"blob": {"sha256": digest}})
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
        if let Some((dest, source)) = self.relink.borrow_mut().take() {
            fs::remove_file(&dest).expect("remove the destination");
            fs::hard_link(source, dest).expect("relink");
        }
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

    fn groups(&self, name: &str) -> Result<Vec<u32>, String> {
        match name {
            "ghost" => Err("no user ghost".to_owned()),
            "other" => Ok(vec![TEAM, STAFF]),
            _ => Ok(self
                .own_groups
                .borrow()
                .clone()
                .unwrap_or_else(|| vec![me().1])),
        }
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

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.ran.borrow_mut().push(argv.to_vec());
        let [program, dashes, database, key] = argv else {
            return Err("not a getent call".to_owned());
        };
        if (program.as_str(), dashes.as_str()) != ("/usr/bin/getent", "--") {
            return Err("not a fixed getent argv".to_owned());
        }
        Ok(self
            .getent
            .borrow()
            .get(&format!("{database} {key}"))
            .cloned()
            .unwrap_or((Some(2), Vec::new())))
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

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.blobs
            .get(digest)
            .cloned()
            .ok_or_else(|| "missing".to_owned())
    }
}

fn owner() -> serde_json::Value {
    json!({"user": "someone", "group": "someone", "mode": "0644"})
}

#[test]
fn file_ensure_places_a_file_and_repeats_without_change() {
    let mut fake = Fake::new();
    let content = fake.put(b"hello\n");
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let input =
        json!({"state": "file", "path": "/srv/a.txt", "content": content, "owner": owner()});
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.read("/srv/a.txt"), b"hello\n");
}

#[test]
fn file_ensure_refuses_a_guarded_file_that_changed() {
    let mut fake = Fake::new();
    fake.write("/srv/a.txt", b"someone else\n");
    let content = fake.put(b"hello\n");
    let input = json!({"state": "file", "path": "/srv/a.txt", "content": content, "owner": owner(), "from_sha256": sha256(b"old\n")});
    assert_eq!(
        file_ensure(&fake, &input).expect_err("conflict").code,
        "owned_revision_conflict"
    );
    assert_eq!(fake.read("/srv/a.txt"), b"someone else\n");
}

#[test]
fn file_ensure_converges_links_folders_and_absence() {
    let fake = Fake::new();
    let folder = json!({"state": "directory", "path": "/srv/d/e", "owner": {"user": "u", "group": "g", "mode": "0750"}});
    assert!(file_ensure(&fake, &folder).expect("folder") >= 1);
    assert_eq!(file_ensure(&fake, &folder), Ok(0));
    let link = json!({"state": "link", "path": "/srv/d/current", "target": "e", "user": "u", "group": "g"});
    assert_eq!(file_ensure(&fake, &link), Ok(1));
    assert_eq!(file_ensure(&fake, &link), Ok(0));
    let absent = json!({"state": "absent", "path": "/srv/d", "recursive": true});
    assert_eq!(file_ensure(&fake, &absent), Ok(1));
    assert_eq!(file_ensure(&fake, &absent), Ok(0));
    assert_eq!(
        file_ensure(&fake, &json!({"state": "absent", "path": "/srv/../etc"}))
            .expect_err("dots")
            .code,
        "host.input_invalid"
    );
}

fn copy(source: &str, dest: &str, mode: &str) -> serde_json::Value {
    json!({"state": "file", "path": dest, "source_path": source, "owner": {"user": "someone", "group": "someone", "mode": mode}})
}

fn mode_of(fake: &Fake, path: &str) -> u32 {
    fs::symlink_metadata(fake.path(path)).expect("meta").mode() & 0o7777
}

#[test]
fn file_ensure_copies_a_source_path_and_repeats_without_change() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::set_permissions(
        fake.path("/src/leaf.key"),
        fs::Permissions::from_mode(0o600),
    )
    .expect("mode");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(
        fake.read("/src/leaf.key"),
        b"key\n",
        "the source is only read"
    );
    assert_eq!(mode_of(&fake, "/src/leaf.key"), 0o600);
}

#[test]
fn file_ensure_from_a_source_repairs_only_the_mode_of_the_same_content() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/dest/leaf.key", b"key\n");
    let before = fs::metadata(fake.path("/dest/leaf.key"))
        .expect("meta")
        .ino();
    assert_eq!(
        file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")),
        Ok(1)
    );
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(
        fs::metadata(fake.path("/dest/leaf.key"))
            .expect("meta")
            .ino(),
        before,
        "the same content is not written again"
    );
    assert_eq!(
        file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")),
        Ok(0)
    );
}

#[test]
fn file_ensure_refuses_a_source_with_another_digest_before_writing() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"other\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(
        file_ensure(&fake, &input).expect_err("mismatch").code,
        "file.source_mismatch"
    );
    assert!(!fake.path("/dest/leaf.key").exists());
    input["source_sha256"] = json!("../../etc/shadow");
    assert_eq!(
        file_ensure(&fake, &input).expect_err("no digest").code,
        "host.input_invalid"
    );
}

#[test]
fn file_ensure_refuses_a_source_that_is_a_link_missing_or_a_folder() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/src/leaf.key"), fake.path("/src/link.key"))
        .expect("link");
    fs::create_dir_all(fake.path("/src/folder")).expect("folder");
    for (source, code) in [
        ("/src/link.key", "file.source_link"),
        ("/src/gone.key", "file.source_missing"),
        ("/src/folder", "file.source_not_file"),
        ("/src/./leaf.key", "host.input_invalid"),
        ("src/leaf.key", "host.input_invalid"),
    ] {
        assert_eq!(
            file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600"))
                .expect_err(source)
                .code,
            code,
            "{source}"
        );
        assert!(!fake.path("/dest/leaf.key").exists(), "{source}");
    }
    // A source behind a folder the executor cannot enter is unreadable, never missing.
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o000)).expect("seal");
    let unreadable = file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600"));
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(
            unreadable.expect_err("unreadable").code,
            "file.ensure_failed"
        );
    }
}

#[test]
fn file_ensure_refuses_a_source_that_is_the_destination() {
    let fake = Fake::new();
    fake.write("/dest/leaf.key", b"key\n");
    fs::hard_link(fake.path("/dest/leaf.key"), fake.path("/dest/hard.key")).expect("hard link");
    for source in ["/dest/leaf.key", "/dest/hard.key"] {
        assert_eq!(
            file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600"))
                .expect_err(source)
                .code,
            "file.source_alias",
            "{source}"
        );
    }
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o640, "nothing changed");
}

#[test]
fn file_ensure_refuses_a_destination_that_becomes_the_source_after_the_source_is_read() {
    // Review counterexample: the destination turns into a hard link to the source between the source's read and the
    // destination's open. With owner or mode drift the source itself was repaired; without, the copy reported 0 changes.
    for (source_mode, case) in [(0o644, "mode drift"), (0o600, "no drift")] {
        let fake = Fake::new();
        fake.write("/src/leaf.key", b"key\n");
        fs::set_permissions(
            fake.path("/src/leaf.key"),
            fs::Permissions::from_mode(source_mode),
        )
        .expect("mode");
        fake.write("/dest/leaf.key", b"other\n");
        *fake.relink.borrow_mut() = Some((fake.path("/dest/leaf.key"), fake.path("/src/leaf.key")));
        assert_eq!(
            file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600"))
                .expect_err(case)
                .code,
            "file.source_alias",
            "{case}"
        );
        assert!(
            fake.relink.borrow().is_none(),
            "{case}: the destination changed between the lookups"
        );
        assert_eq!(
            mode_of(&fake, "/src/leaf.key"),
            source_mode,
            "{case}: the source is never changed"
        );
        assert_eq!(fake.read("/src/leaf.key"), b"key\n", "{case}");
    }
}

#[test]
fn file_ensure_from_a_source_replaces_a_destination_link_and_keeps_the_guard() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/elsewhere/target", b"keep\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/elsewhere/target"), fake.path("/dest/leaf.key"))
        .expect("link");
    let mut guarded = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    guarded["from_sha256"] = json!(sha256(b"keep\n"));
    assert_eq!(
        file_ensure(&fake, &guarded).expect_err("a link").code,
        "file.ensure_failed"
    );
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key"))
        .expect("link")
        .file_type()
        .is_symlink());
    assert_eq!(
        file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")),
        Ok(1)
    );
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key"))
        .expect("file")
        .file_type()
        .is_file());
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(
        fake.read("/elsewhere/target"),
        b"keep\n",
        "the file behind the link is never written"
    );
    assert_eq!(mode_of(&fake, "/elsewhere/target"), 0o640);
    fake.write("/dest/leaf.key", b"someone else\n");
    assert_eq!(
        file_ensure(&fake, &guarded).expect_err("conflict").code,
        "owned_revision_conflict"
    );
    assert_eq!(fake.read("/dest/leaf.key"), b"someone else\n");
}

#[test]
fn file_ensure_takes_exactly_one_of_content_and_source_path() {
    let mut fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let content = fake.put(b"key\n");
    let mut both = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    both["content"] = content.clone();
    let neither = json!({"state": "file", "path": "/dest/leaf.key", "owner": owner()});
    let digest_on_blob = json!({"state": "file", "path": "/dest/leaf.key", "content": content, "source_sha256": sha256(b"key\n"), "owner": owner()});
    for input in [both, neither, digest_on_blob] {
        assert_eq!(
            file_ensure(&fake, &input).expect_err("one source").code,
            "host.input_invalid",
            "{input}"
        );
    }
    assert!(!fake.path("/dest/leaf.key").exists());
}

#[test]
fn dotenv_ensure_sets_the_last_key_and_appends_a_missing_one() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\nAPP_URL=old\nAPP_URL=older\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "APP_URL", "value": "https://x.test"}, {"key": "NEW", "value": "y"}]});
    assert_eq!(dotenv_ensure(&fake, &input), Ok(1));
    assert_eq!(
        fake.read("/app/.env"),
        b"A=1\nAPP_URL=old\nAPP_URL=https://x.test\nNEW=y\n"
    );
    assert_eq!(
        fs::metadata(fake.path("/app/.env")).expect("meta").mode() & 0o7777,
        0o640
    );
    assert_eq!(dotenv_ensure(&fake, &input), Ok(0));
    let missing =
        json!({"path": "/app/none.env", "user": "u", "values": [{"key": "A", "value": "1"}]});
    assert_eq!(
        dotenv_ensure(&fake, &missing).expect_err("missing").code,
        "dotenv.ensure_failed"
    );
}

#[test]
fn unit_ensure_changes_only_what_differs() {
    let fake = Fake::new();
    let input =
        json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000});
    assert_eq!(unit_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.ran("start") + fake.ran("enable"), 0);
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})
        ),
        Ok(2)
    );
    assert_eq!(unit_ensure(&fake, &json!({"unit": "--now.service", "enabled": true, "state": "running", "budget_ms": 1000})).expect_err("flag").code, "host.input_invalid");
}

#[test]
fn unit_ensure_fails_when_systemd_cannot_be_read() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = None;
    // An unread unit is no stopped unit (review counterexample: a read error passed as disabled and stopped).
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})
        )
        .expect_err("unread")
        .code,
        "unit.ensure_failed"
    );
}

#[test]
fn probe_waits_for_the_expectation_within_its_budget() {
    let fake = Fake::new();
    fake.answers
        .borrow_mut()
        .push(("/usr/bin/curl", "{\"a.test\"}".to_owned()));
    let input =
        json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "lacks": ["\"a.test\""]});
    assert_eq!(
        probe(&fake, &input).expect_err("still served").code,
        "http.probe_unmet"
    );
    assert_eq!(
        probe(
            &fake,
            &json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "contains": ["a.test"]})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(
        probe(
            &fake,
            &json!({"url": "file:///etc/shadow", "budget_ms": 1000})
        )
        .expect_err("scheme")
        .code,
        "host.input_invalid"
    );
}

#[test]
fn a_blob_must_be_a_digest_whose_bytes_hash_to_it() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let traversal = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": "../../etc/shadow"}}, "owner": owner()});
    assert_eq!(
        file_ensure(&fake, &traversal).expect_err("a path").code,
        "host.input_invalid"
    );
    let digest = sha256(b"promised");
    fake.blobs
        .insert(digest.clone(), b"something else".to_vec());
    let swapped = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": digest}}, "owner": owner()});
    assert_eq!(
        file_ensure(&fake, &swapped).expect_err("other bytes").code,
        "host.content_missing"
    );
    assert!(!fake.path("/srv/a").exists());
}

#[test]
fn file_ensure_never_changes_a_folder_through_a_link_and_a_guard_needs_the_file() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/real")).expect("folder");
    fs::set_permissions(fake.path("/srv/real"), fs::Permissions::from_mode(0o755)).expect("mode");
    std::os::unix::fs::symlink(fake.path("/srv/real"), fake.path("/srv/link")).expect("link");
    let folder = json!({"state": "directory", "path": "/srv/link", "owner": {"user": "u", "group": "g", "mode": "0700"}});
    assert_eq!(
        file_ensure(&fake, &folder).expect_err("a link").code,
        "file.ensure_failed"
    );
    assert_eq!(
        fs::metadata(fake.path("/srv/real")).expect("real").mode() & 0o7777,
        0o755,
        "the folder behind the link keeps its mode"
    );
    // A guard that names rendered-from bytes fails on a missing file (review counterexample: the file was made).
    let content = fake.put(b"hello\n");
    let guarded = json!({"state": "file", "path": "/srv/gone.txt", "content": content, "owner": owner(), "from_sha256": sha256(b"old\n")});
    assert_eq!(
        file_ensure(&fake, &guarded).expect_err("absent").code,
        "owned_revision_conflict"
    );
    assert!(!fake.path("/srv/gone.txt").exists());
}

#[test]
fn dotenv_ensure_refuses_a_key_named_twice() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "A", "value": "2"}, {"key": "A", "value": "3"}]});
    assert_eq!(
        dotenv_ensure(&fake, &input).expect_err("conflict").code,
        "host.input_invalid"
    );
    assert_eq!(fake.read("/app/.env"), b"A=1\n");
}

#[test]
fn probe_passes_the_url_literally_and_refuses_an_answer_after_its_budget() {
    let fake = Fake::new();
    fake.answers
        .borrow_mut()
        .push(("/usr/bin/curl", "ok".to_owned()));
    assert_eq!(
        probe(
            &fake,
            &json!({"url": "http://127.0.0.1/{a,b}", "budget_ms": 600, "contains": ["ok"]})
        ),
        Ok(Probed { output: None })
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
            &json!({"url": "http://127.0.0.1/", "budget_ms": 600, "contains": ["ok"]})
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

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.fake.status(seconds, argv)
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

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.fake.blob(digest)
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
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})
        )
        .expect_err("still activating")
        .code,
        "unit.ensure_failed"
    );
    *fake.transition.borrow_mut() = Some("deactivating");
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})
        )
        .expect_err("still deactivating")
        .code,
        "unit.ensure_failed"
    );
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "stopped"})
        )
        .expect_err("no budget")
        .code,
        "host.input_invalid"
    );
}

#[test]
fn unit_ensure_keeps_its_budget_across_the_whole_action() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, true));
    // Review counterexample: a 20 ms budget is below what a bounded systemctl call can keep.
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 20})
        )
        .expect_err("below the floor")
        .code,
        "host.input_invalid"
    );
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})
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
        file_read(&fake, &json!({"path": "/etc/gone.conf"})).expect("absent"),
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
            file_read(&fake, &json!({"path": path}))
                .expect_err(path)
                .code,
            "host.input_invalid",
            "{path}"
        );
    }
    assert_eq!(
        file_read(&fake, &json!({"path": "/etc/app.conf", "content": true}))
            .expect_err("unknown field")
            .code,
        "host.input_invalid"
    );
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
        listing: None,
    };
    let first = file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read");
    assert_eq!(first, expected);
    assert_eq!(
        file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("repeat"),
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
    let wire = serde_json::to_value(&first).expect("json");
    assert_eq!(
        wire,
        json!({"state": "present", "type": "file", "sha256": sha256(b"listen = 9000\n"), "uid": uid, "gid": gid, "mode": "4640"})
    );
    assert_eq!(
        serde_json::to_value(Read::Absent).expect("json"),
        json!({"state": "absent"})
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
            file_read(&fake, &json!({"path": path})).expect(path),
            Read::Present {
                kind: "symlink",
                sha256: None,
                uid,
                gid,
                mode: "0777".to_owned(),
                content: None,
                size: None,
                listing: None
            },
            "{path}"
        );
    }
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o2750)).expect("mode");
    assert_eq!(
        file_read(&fake, &json!({"path": "/srv/site"})).expect("folder"),
        Read::Present {
            kind: "directory",
            sha256: None,
            uid,
            gid,
            mode: "2750".to_owned(),
            content: None,
            size: None,
            listing: None
        }
    );
}

#[test]
fn file_read_entries_answers_a_stored_target_and_bounded_directory_names_without_following() {
    let fake = Fake::new();
    let (uid, gid) = me();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink("app.conf", fake.path("/etc/link.conf")).expect("link");
    std::os::unix::fs::symlink("../outside", fake.path("/etc/up.conf")).expect("stored");
    let link = file_read(
        &fake,
        &json!({"path": "/etc/link.conf", "entries": {"limit": 4}}),
    )
    .expect("link");
    assert_eq!(
        link,
        Read::Present {
            kind: "symlink",
            sha256: None,
            uid,
            gid,
            mode: "0777".into(),
            content: None,
            size: None,
            listing: Some(super::read::Listing::Target {
                target: "app.conf".into()
            })
        }
    );
    assert_eq!(
        fake.read("/etc/app.conf"),
        b"listen = 9000\n",
        "the target is not opened"
    );
    let up = file_read(
        &fake,
        &json!({"path": "/etc/up.conf", "entries": {"limit": 1}}),
    )
    .expect("stored");
    assert!(
        matches!(up, Read::Present { kind: "symlink", listing: Some(super::read::Listing::Target { target }), .. } if target == "../outside")
    );
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o755)).expect("mode");
    for name in ["c", "a", "b"] {
        fake.write(&format!("/srv/site/{name}"), b"x");
    }
    let listed = file_read(
        &fake,
        &json!({"path": "/srv/site", "entries": {"limit": 2}}),
    )
    .expect("directory");
    assert_eq!(
        listed,
        Read::Present {
            kind: "directory",
            sha256: None,
            uid,
            gid,
            mode: "0755".into(),
            content: None,
            size: None,
            listing: Some(super::read::Listing::Names {
                names: vec!["a".into(), "b".into()],
                truncated: true
            })
        }
    );
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/etc/app.conf", "entries": {"limit": 1}})
        )
        .expect("file"),
        Read::Present {
            kind: "file",
            sha256: None,
            uid,
            gid,
            mode: "0640".into(),
            content: None,
            size: None,
            listing: Some(super::read::Listing::Absent)
        }
    );
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/srv/gone", "entries": {"limit": 1}})
        )
        .expect("absent"),
        Read::Absent
    );
    for path in ["/etc/../app.conf", "/etc/./app.conf"] {
        assert_eq!(
            file_read(&fake, &json!({"path": path, "entries": {"limit": 1}}))
                .expect_err(path)
                .code,
            "host.input_invalid",
            "{path}"
        );
    }
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/srv/site", "entries": {"limit": 0}})
        )
        .expect_err("limit")
        .code,
        "host.input_invalid"
    );
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_entries_continues_after_a_name_and_keeps_the_directory_access_time() {
    let fake = Fake::new();
    let (uid, gid) = me();
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o755)).expect("mode");
    for name in ["c", "a", "b"] {
        fake.write(&format!("/srv/site/{name}"), b"x");
    }
    // An access time older than the change time, so relatime would update it on a plain listing.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
    fs::File::options()
        .read(true)
        .open(fake.path("/srv/site"))
        .expect("open")
        .set_times(fs::FileTimes::new().set_accessed(old))
        .expect("old atime");
    let before = fs::metadata(fake.path("/srv/site")).expect("meta");
    assert_eq!(before.atime(), 946_684_800);
    let page = file_read(
        &fake,
        &json!({"path": "/srv/site", "entries": {"limit": 2}}),
    )
    .expect("page");
    assert_eq!(
        page,
        Read::Present {
            kind: "directory",
            sha256: None,
            uid,
            gid,
            mode: "0755".into(),
            content: None,
            size: None,
            listing: Some(super::read::Listing::Names {
                names: vec!["a".into(), "b".into()],
                truncated: true
            })
        }
    );
    assert_eq!(
        fs::metadata(fake.path("/srv/site")).expect("meta").atime(),
        before.atime(),
        "listing does not touch the access time"
    );
    let next = file_read(
        &fake,
        &json!({"path": "/srv/site", "entries": {"limit": 2, "after": "b"}}),
    )
    .expect("next");
    assert_eq!(
        next,
        Read::Present {
            kind: "directory",
            sha256: None,
            uid,
            gid,
            mode: "0755".into(),
            content: None,
            size: None,
            listing: Some(super::read::Listing::Names {
                names: vec!["c".into()],
                truncated: false
            })
        }
    );
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink("app.conf", fake.path("/etc/link.conf")).expect("link");
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/etc/link.conf", "entries": {"limit": 1, "after": "b"}})
        )
        .expect_err("after on a link")
        .code,
        "host.input_invalid"
    );
    for after in ["", ".", "..", "a/b"] {
        assert_eq!(
            file_read(
                &fake,
                &json!({"path": "/srv/site", "entries": {"limit": 1, "after": after}})
            )
            .expect_err(after)
            .code,
            "host.input_invalid",
            "{after}"
        );
    }
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/srv/site", "entries": {"limit": 1, "after": null}})
        )
        .expect_err("null")
        .code,
        "host.input_invalid"
    );
}

#[test]
fn file_read_fails_a_read_error_and_never_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // A plain file where a folder must be is a read error, also for root.
    assert_eq!(
        file_read(&fake, &json!({"path": "/etc/app.conf/child"}))
            .expect_err("not a folder")
            .code,
        "file.read_failed"
    );
    fs::set_permissions(
        fake.path("/etc/app.conf"),
        fs::Permissions::from_mode(0o000),
    )
    .expect("seal file");
    let unreadable_file = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o000)).expect("seal folder");
    let unreadable_folder = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    let behind_folder = file_read(&fake, &json!({"path": "/etc/gone.conf"}));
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
        file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read"),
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
    let range = json!({"offset": 0, "length": 32_768});
    for path in ["/etc/link.conf", "/etc/pipe", "/srv/site"] {
        assert_eq!(
            file_read(&fake, &json!({"path": path, "content": range}))
                .expect_err(path)
                .code,
            "file.read_failed",
            "{path}"
        );
        // Without content each still answers what it is.
        assert!(
            matches!(
                file_read(&fake, &json!({"path": path})).expect(path),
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
        file_read(&fake, &json!({"path": "/etc/gone.conf", "content": range})).expect("absent"),
        Read::Absent
    );
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
}

#[test]
fn file_read_refuses_a_content_length_outside_one_to_32_kib_and_any_other_shape() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    for length in [1, 32_768] {
        assert!(
            file_read(
                &fake,
                &json!({"path": "/etc/app.conf", "content": {"offset": 0, "length": length}})
            )
            .is_ok(),
            "{length}"
        );
    }
    let refused = [
        json!({"offset": 0, "length": 0}),
        json!({"offset": 0, "length": 32_769}),
        json!({"offset": 0, "length": 4_294_967_296_u64}),
        json!({"offset": 0, "length": -1}),
        json!({"offset": -1, "length": 1}),
        json!({"offset": 1.5, "length": 1}),
        json!({"offset": 0}),
        json!({"length": 1}),
        json!({"offset": 0, "length": 1, "end": 1}),
        json!({"offset": "0", "length": 1}),
        json!([0, 1]),
        json!(null),
        json!(true),
        json!("0-1"),
    ];
    for content in refused {
        assert_eq!(
            file_read(&fake, &json!({"path": "/etc/app.conf", "content": content}))
                .expect_err("refused")
                .code,
            "host.input_invalid",
            "{content}"
        );
    }
    // A bad range on a missing path refuses too, before any open.
    assert_eq!(
        file_read(
            &fake,
            &json!({"path": "/etc/gone.conf", "content": {"offset": 0, "length": 0}})
        )
        .expect_err("refused")
        .code,
        "host.input_invalid"
    );
    // A positional order holds the path alone, as before content existed.
    assert!(matches!(
        file_read(&fake, &json!(["/etc/app.conf"])).expect("positional"),
        Read::Present {
            content: None,
            size: None,
            ..
        }
    ));
    assert_eq!(
        file_read(&fake, &json!(["/etc/app.conf", {"offset": 0, "length": 1}]))
            .expect_err("positional range")
            .code,
        "host.input_invalid"
    );
}

#[test]
fn file_read_without_content_answers_the_same_bytes_as_before() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    let (uid, gid) = me();
    let answer =
        serde_json::json!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read"))
            .to_string();
    // The executor's line, `json!(answer)`, as main encodes it with and without preserve_order.
    let main = json!({"state": "present", "type": "file", "sha256": sha256(b"listen = 9000\n"), "uid": uid, "gid": gid, "mode": "0640"}).to_string();
    assert_eq!(answer, main);
    assert!(
        !answer.contains("size") && !answer.contains("content"),
        "{answer}"
    );
}

const WEB: u32 = 40_001;
const OTHER_USER: u32 = 40_002;
const TEAM: u32 = 40_003;
/// A second group of the `other` account.
const STAFF: u32 = 40_004;

/// An account database as `getent` answers it: an ordinary user, and www-data, whose home is not below /home.
fn accounts() -> Fake {
    let fake = Fake::new();
    for (database, key, line) in [
        (
            "passwd",
            "alice",
            "alice:x:1000:1000:Alice:/home/alice:/bin/bash",
        ),
        (
            "passwd",
            "www-data",
            "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
        ),
        ("group", "1000", "alice:x:1000:"),
        ("group", "33", "www-data:x:33:caddy"),
    ] {
        fake.answer(database, key, Some(0), format!("{line}\n").as_bytes());
    }
    fake
}

impl Fake {
    fn answer(&self, database: &str, key: &str, code: Option<i32>, out: &[u8]) {
        self.getent
            .borrow_mut()
            .insert(format!("{database} {key}"), (code, out.to_vec()));
    }
}

#[test]
fn account_read_answers_an_existing_users_ids_primary_group_and_home() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "alice"})).expect("read");
    assert_eq!(
        read,
        Account::Present {
            user: "alice".to_owned(),
            uid: 1000,
            gid: 1000,
            group: "alice".to_owned(),
            home: "/home/alice".to_owned()
        }
    );
    // The answer holds the ids, the group's name and the home, and nothing else: no password and no shadow data.
    assert_eq!(
        serde_json::to_value(&read).expect("json"),
        json!({"state": "present", "user": "alice", "uid": 1000, "gid": 1000, "group": "alice", "home": "/home/alice"})
    );
    // Two fixed getent calls with `--` first; only the checked name and the gid it read are arguments.
    assert_eq!(
        *fake.ran.borrow(),
        [
            strings(&["/usr/bin/getent", "--", "passwd", "alice"]),
            strings(&["/usr/bin/getent", "--", "group", "1000"])
        ]
    );
}

#[test]
fn account_read_answers_the_home_nss_holds() {
    let fake = accounts();
    assert_eq!(
        account_read(&fake, &json!({"user": "www-data"})).expect("read"),
        Account::Present {
            user: "www-data".to_owned(),
            uid: 33,
            gid: 33,
            group: "www-data".to_owned(),
            home: "/var/www".to_owned()
        }
    );
}

#[test]
fn account_read_answers_absent_only_when_getent_passwd_has_no_such_user() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "nobody-here"})).expect("absent");
    assert_eq!(read, Account::Absent);
    assert_eq!(
        serde_json::to_value(read).expect("json"),
        json!({"state": "absent"})
    );
    assert_eq!(
        *fake.ran.borrow(),
        [strings(&["/usr/bin/getent", "--", "passwd", "nobody-here"])]
    );
}

#[test]
fn account_read_takes_only_a_user_object() {
    let fake = accounts();
    for user in [
        "",
        "Alice",
        "al ice",
        "../root",
        "a\0b",
        "-alice",
        "--help",
        "a:b",
        "a234567890123456789012345678901234",
    ] {
        assert_eq!(
            account_read(&fake, &json!({"user": user}))
                .expect_err(user)
                .code,
            "host.input_invalid",
            "{user}"
        );
    }
    for input in [
        json!({"user": "alice", "shadow": true}),
        json!({}),
        json!(["www-data"]),
        json!("www-data"),
        json!({"user": 33}),
    ] {
        assert_eq!(
            account_read(&fake, &input)
                .expect_err("not a user object")
                .code,
            "host.input_invalid",
            "{input}"
        );
    }
    assert!(fake.ran.borrow().is_empty(), "a refused input runs nothing");
}

#[test]
fn account_read_fails_a_primary_group_nss_cannot_resolve() {
    let fake = accounts();
    fake.answer("group", "1000", Some(2), b"");
    assert_eq!(
        account_read(&fake, &json!({"user": "alice"}))
            .expect_err("no primary group")
            .code,
        "account.read_failed"
    );
}

#[test]
fn account_read_fails_every_other_getent_answer_and_never_answers_absent() {
    // 1: a bad argument; 3: enumeration unsupported; 124: the time limit; 127: no getent; None: killed by a signal.
    for code in [Some(1), Some(3), Some(124), Some(127), None] {
        let fake = accounts();
        fake.answer("passwd", "alice", code, b"");
        assert_eq!(
            account_read(&fake, &json!({"user": "alice"}))
                .expect_err("passwd")
                .code,
            "account.read_failed",
            "{code:?}"
        );
        let fake = accounts();
        fake.answer("group", "1000", code, b"");
        assert_eq!(
            account_read(&fake, &json!({"user": "alice"}))
                .expect_err("group")
                .code,
            "account.read_failed",
            "{code:?}"
        );
    }
}

#[test]
fn account_read_fails_a_line_it_cannot_parse() {
    for line in [
        "",
        "garbage\n",
        "alice:x:1000:1000:Alice:/home/alice\n",
        "alice:x:1000:1000:A:/home/alice:/bin/sh:extra\n",
        "alice:x:-1:1000::/home/alice:/bin/sh\n",
        "alice:x:1000:abc::/home/alice:/bin/sh\n",
        ":x:1000:1000::/home/alice:/bin/sh\n",
        "alice:x:1000:1000::/home/alice:/bin/sh\nalice:x:1001:1001::/home/a:/bin/sh\n",
    ] {
        let fake = accounts();
        fake.answer("passwd", "alice", Some(0), line.as_bytes());
        assert_eq!(
            account_read(&fake, &json!({"user": "alice"}))
                .expect_err(line)
                .code,
            "account.read_failed",
            "{line}"
        );
    }
    for line in [
        "",
        "alice\n",
        "alice:x:1001:\n",
        ":x:1000:\n",
        "alice:x:1000\n",
    ] {
        let fake = accounts();
        fake.answer("group", "1000", Some(0), line.as_bytes());
        assert_eq!(
            account_read(&fake, &json!({"user": "alice"}))
                .expect_err(line)
                .code,
            "account.read_failed",
            "{line}"
        );
    }
}

#[test]
fn account_read_answers_the_canonical_name_nss_resolves() {
    // A source such as sss or LDAP may resolve an alias or a case-folded name to its canonical account.
    let fake = accounts();
    fake.answer(
        "passwd",
        "alice-ad",
        Some(0),
        b"alice:x:1000:1000:Alice:/home/alice:/bin/bash\n",
    );
    let read = account_read(&fake, &json!({"user": "alice-ad"})).expect("read");
    assert_eq!(
        read,
        Account::Present {
            user: "alice".to_owned(),
            uid: 1000,
            gid: 1000,
            group: "alice".to_owned(),
            home: "/home/alice".to_owned()
        }
    );
}

#[test]
fn account_read_fails_bytes_that_are_not_utf8_and_never_changes_them() {
    let fake = accounts();
    fake.answer(
        "passwd",
        "alice",
        Some(0),
        b"alice:x:1000:1000::/home/al\xffice:/bin/sh\n",
    );
    assert_eq!(
        account_read(&fake, &json!({"user": "alice"}))
            .expect_err("home")
            .code,
        "account.read_failed"
    );
    let fake = accounts();
    fake.answer("group", "1000", Some(0), b"al\xe9ice:x:1000:\n");
    assert_eq!(
        account_read(&fake, &json!({"user": "alice"}))
            .expect_err("group")
            .code,
        "account.read_failed"
    );
    // Valid UTF-8 beyond ASCII passes unchanged.
    let fake = accounts();
    fake.answer(
        "passwd",
        "alice",
        Some(0),
        "alice:x:1000:1000::/home/ali\u{e7}e:/bin/sh\n".as_bytes(),
    );
    assert!(
        matches!(account_read(&fake, &json!({"user": "alice"})).expect("read"), Account::Present { home, .. } if home == "/home/ali\u{e7}e")
    );
}

#[test]
fn the_getent_argv_queries_one_key_also_under_posixly_correct() {
    // The host's real getent, with and without POSIXLY_CORRECT, which stops option parsing at the first operand.
    let run = |argv: &[String], posix: bool| {
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]).env_remove("POSIXLY_CORRECT");
        if posix {
            command.env("POSIXLY_CORRECT", "1");
        }
        let output = command.output().expect("getent runs");
        (
            output.status.code(),
            String::from_utf8(output.stdout).expect("utf-8"),
        )
    };
    for posix in [false, true] {
        let (code, out) = run(&account::getent_argv("passwd", "root"), posix);
        assert_eq!(code, Some(0), "posix {posix}");
        assert_eq!(
            out.lines().collect::<Vec<_>>().len(),
            1,
            "posix {posix}: {out}"
        );
        assert!(out.starts_with("root:"), "posix {posix}: {out}");
    }
    // The argv with `--` after the database reads `--` as a second key under POSIXLY_CORRECT, and exits 2.
    assert_eq!(
        run(&strings(&["/usr/bin/getent", "passwd", "--", "root"]), true).0,
        Some(2)
    );
}

#[test]
fn account_read_repeated_answers_the_same() {
    let fake = accounts();
    for user in ["alice", "www-data", "nobody-here"] {
        let first = account_read(&fake, &json!({"user": user})).expect(user);
        assert_eq!(
            account_read(&fake, &json!({"user": user})).expect(user),
            first,
            "{user}"
        );
    }
}

#[test]
fn account_read_reads_the_hosts_own_account_database() {
    // The Node's system, through the real getent: root's home is /root, not /home/root.
    let system = NodeSystem::new();
    assert_eq!(
        account_read(&system, &json!({"user": "root"})).expect("root"),
        Account::Present {
            user: "root".to_owned(),
            uid: 0,
            gid: 0,
            group: "root".to_owned(),
            home: "/root".to_owned()
        }
    );
    assert_eq!(
        account_read(&system, &json!({"user": "no-such-user-here"})).expect("absent"),
        Account::Absent
    );
}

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
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &content.base64)
        .expect("base64");
    assert_eq!(
        usize::try_from(content.length).expect("length"),
        bytes.len(),
        "length counts the bytes"
    );
    (bytes, sha256.clone(), *size)
}

#[test]
fn file_read_answers_a_large_file_in_ranges_that_join_to_its_one_digest() {
    let fake = Fake::new();
    // beast's Caddyfile is 164,319 bytes: six ranges of 32 KiB, the last 479 bytes.
    let file = noise(164_319, 0);
    fake.write("/etc/caddy/Caddyfile", &file);
    let mut joined = Vec::new();
    for at in 0..6u64 {
        let read = file_read(&fake, &json!({"path": "/etc/caddy/Caddyfile", "content": {"offset": at * 32_768, "length": 32_768}})).expect("range");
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
        // The answer holds its fields alone, and a full range fits one reply with room to spare.
        let wire = serde_json::to_value(&read).expect("json");
        let mut keys: Vec<&str> = wire
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["content", "gid", "mode", "sha256", "size", "state", "type", "uid"]
        );
        let mut range_keys: Vec<&str> = wire["content"]
            .as_object()
            .expect("range")
            .keys()
            .map(String::as_str)
            .collect();
        range_keys.sort_unstable();
        assert_eq!(range_keys, ["base64", "length", "offset"]);
        let line = wire.to_string();
        assert!(
            line.len() < 48 * 1024 && crate::output_fits(&line),
            "range {at}: {} bytes",
            line.len()
        );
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
        range_of(
            &file_read(
                &fake,
                &json!({"path": path, "content": {"offset": offset, "length": length}}),
            )
            .expect("range"),
        )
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
    let wire = serde_json::to_value(
        file_read(
            &fake,
            &json!({"path": "/etc/app.conf", "content": {"offset": 14, "length": 1}}),
        )
        .expect("past"),
    )
    .expect("json");
    assert_eq!(
        wire["content"],
        json!({"offset": 14, "length": 0, "base64": ""})
    );
    assert_eq!(wire["size"], json!(14));
}

#[test]
fn file_read_ranges_of_a_file_rewritten_between_them_answer_different_digests() {
    let fake = Fake::new();
    let before = noise(65_536, 0);
    fake.write("/etc/caddy/Caddyfile", &before);
    let range = |offset: u64| json!({"path": "/etc/caddy/Caddyfile", "content": {"offset": offset, "length": 32_768}});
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
fn file_read_entries_stops_before_the_relay_bound_when_a_name_needs_escaping() {
    let fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/wide")).expect("folder");
    for index in 0..64 {
        let name = format!("{index:02}{}", "\"".repeat(250));
        fs::write(fake.path(&format!("/srv/wide/{name}")), b"x").expect("name");
    }
    let read = file_read(
        &fake,
        &json!({"path": "/srv/wide", "entries": {"limit": 64}}),
    )
    .expect("wide");
    let Read::Present {
        listing:
            Some(super::read::Listing::Names {
                names,
                truncated: true,
            }),
        ..
    } = &read
    else {
        panic!("cut listing: {read:?}")
    };
    assert!(!names.is_empty() && names.len() < 64, "{names:?}");
    let line = serde_json::json!(&read).to_string();
    assert!(crate::output_fits(&line), "{} bytes", line.len());
    let last = names.last().expect("one name").clone();
    let rest = file_read(
        &fake,
        &json!({"path": "/srv/wide", "entries": {"limit": 8, "after": last}}),
    )
    .expect("rest");
    let Read::Present {
        listing: Some(super::read::Listing::Names { names: more, .. }),
        ..
    } = &rest
    else {
        panic!("rest: {rest:?}")
    };
    assert!(!more.is_empty() && more[0].as_str() > last.as_str());
    assert!(crate::output_fits(&serde_json::json!(&rest).to_string()));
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
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 5000})
        ),
        Ok(1)
    );
    assert_eq!(
        unit_ensure(
            &fake,
            &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 5000})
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

#[test]
fn curl_keeps_only_the_proxy_settings_of_the_service() {
    let service = |name: &str| match name {
        "HTTPS_PROXY" | "https_proxy" => Some("http://10.232.2.1:3128".to_owned()),
        "NO_PROXY" => Some("localhost,.orbit,10.45.0.0/24".to_owned()),
        "http_proxy" => Some(String::new()),
        "HTTP_PROXY" => Some("x".repeat(MAX_PROXY_SETTING + 1)),
        "PATH" | "HOME" | "CURL_HOME" | "ORBIT_SECRET" | "ALL_PROXY" => Some("kept out".to_owned()),
        _ => None,
    };
    assert_eq!(
        proxy_env(service),
        vec![
            ("HTTPS_PROXY", "http://10.232.2.1:3128".to_owned()),
            ("https_proxy", "http://10.232.2.1:3128".to_owned()),
            ("NO_PROXY", "localhost,.orbit,10.45.0.0/24".to_owned()),
        ]
    );
    assert_eq!(proxy_env(|_| None), Vec::new());
}

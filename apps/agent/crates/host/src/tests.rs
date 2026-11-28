use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde_json::json;

use super::*;

/// What a command answers: its exit code, `None` for a signal, and its output bytes.
type Answer = (Option<i32>, Vec<u8>);

/// A scratch root: every user and group is the test's own, blobs live in a map, and commands are recorded and answered
/// by the first rule whose program they run.
struct Fake {
    root: tempfile::TempDir,
    blobs: BTreeMap<String, Vec<u8>>,
    fail: RefCell<Vec<&'static str>>,
    answers: RefCell<Vec<(&'static str, String)>>,
    ran: RefCell<Vec<Vec<String>>>,
    /// The `set_xattr` call that fails, counted from 1.
    fail_set: std::cell::Cell<Option<usize>>,
    /// The `set_xattr` call after which the next attribute read fails, counted from 1.
    fail_read_after: std::cell::Cell<Option<usize>>,
    sets: std::cell::Cell<usize>,
    fail_next_read: std::cell::Cell<bool>,
    /// The test unit: enabled, running; `None` when systemd cannot be read.
    unit: RefCell<Option<(bool, bool)>>,
    /// An `ActiveState` systemd reports instead, such as a unit stuck `activating`.
    transition: RefCell<Option<&'static str>>,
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
}

impl Fake {
    fn new() -> Self {
        Self { root: tempfile::tempdir().expect("a scratch root"), blobs: BTreeMap::new(), fail: RefCell::default(), answers: RefCell::default(), ran: RefCell::default(), fail_set: std::cell::Cell::default(), fail_read_after: std::cell::Cell::default(), sets: std::cell::Cell::default(), fail_next_read: std::cell::Cell::default(), unit: RefCell::new(Some((true, true))), transition: RefCell::default(), stop: RefCell::default(), seal: RefCell::default(), relink: RefCell::default(), getent: RefCell::default() }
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
        if let Some((_, folder)) = self.seal.borrow().as_ref().filter(|(program, _)| argv.iter().any(|arg| arg == program)) {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).expect("seal");
        }
    }

    fn ran(&self, program: &str) -> usize {
        self.ran.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == program)).count()
    }
}

/// The test's own user and group: it owns its scratch files.
fn me() -> (u32, u32) {
    let own = tempfile::tempfile().expect("a file").metadata().expect("meta");
    (own.uid(), own.gid())
}

impl System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }

    #[expect(clippy::panic_in_result_fn, reason = "a scripted stop stands for a crash of the executor")]
    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        assert!(!self.stop.borrow().is_some_and(|program| argv.iter().any(|arg| arg == program)), "the executor stopped");
        self.seal_after(argv);
        if self.fail.borrow().iter().any(|program| argv.iter().any(|arg| arg == program)) {
            return Err("scripted failure".to_owned());
        }
        if let Some((_, out)) = self.answers.borrow().iter().find(|(program, _)| argv.iter().any(|arg| arg == program)) {
            return Ok(out.clone());
        }
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        match words.iter().find(|arg| arg.starts_with('/') && (arg.ends_with("systemctl") || arg.ends_with("update-ca-certificates") || arg.ends_with("openssl"))) {
            Some(&"/usr/bin/systemctl") => {
                let mut unit = self.unit.borrow_mut();
                let Some((enabled, running)) = unit.as_mut() else { return Err("Failed to connect to bus".to_owned()) };
                let active = self.transition.borrow().unwrap_or(if *running { "active" } else { "inactive" });
                match words[1] {
                    "show" => Ok(format!("LoadState=loaded\nActiveState={active}\nUnitFileState={}\n", if *enabled { "enabled" } else { "disabled" })),
                    "enable" => { *enabled = true; Ok(String::new()) }
                    "disable" => { *enabled = false; Ok(String::new()) }
                    "start" => { *running = true; Ok(String::new()) }
                    "stop" => { *running = false; Ok(String::new()) }
                    _ => Ok(String::new()),
                }
            }
            Some(&"/usr/bin/openssl") => {
                if words.get(1) == Some(&"rehash") {
                    rehash(Path::new(words[2]));
                    return Ok(String::new());
                }
                let file = words.last().expect("a file");
                let file = if file.starts_with(&*self.root().to_string_lossy()) { Path::new(file).to_path_buf() } else { self.path(file) };
                // `verify -CAfile <bundle> <file>`: trusted when the bundle holds the file's certificate.
                // `verify -CApath <folder> <file>`: openssl's folder lookup, `<hash>.0`, `<hash>.1`… until the first gap.
                if words.contains(&"verify") && words.contains(&"-CApath") {
                    let folder = Path::new(words[words.iter().position(|arg| *arg == "-CApath").expect("-CApath") + 1]);
                    let held = fs::read(&file).unwrap_or_default();
                    let found = (0..100).map(|index| folder.join(format!("{}.{index}", subject_hash(&held)))).take_while(|link| fs::metadata(link).is_ok()).any(|link| fs::read(link).is_ok_and(|bytes| squash_pem(&bytes) == squash_pem(&held)));
                    return if found && !held.is_empty() { Ok(format!("{}: OK\n", file.display())) } else { Err(format!("error 20 at 0 depth lookup: unable to get local issuer certificate\nerror {}: verification failed", file.display())) };
                }
                if words.contains(&"verify") {
                    let squash = |bytes: Vec<u8>| String::from_utf8_lossy(&bytes).split_whitespace().collect::<String>().replace("-----BEGINCERTIFICATE-----", "").replace("-----ENDCERTIFICATE-----", "");
                    let held = squash(fs::read(&file).unwrap_or_default());
                    let named = words[words.iter().position(|arg| *arg == "-CAfile").expect("-CAfile") + 1];
                    let bundle = squash(fs::read(named).unwrap_or_default());
                    return if !held.is_empty() && bundle.contains(&held) { Ok(format!("{}: OK\n", file.display())) } else { Err(format!("error 20 at 0 depth lookup: unable to get local issuer certificate\nerror {}: verification failed", file.display())) };
                }
                match fs::read(file) {
                    Ok(bytes) if bytes.starts_with(b"-----BEGIN CERTIFICATE-----") => Ok(format!("{}\n", subject_hash(&bytes))),
                    _ => Err("unable to load certificate".to_owned()),
                }
            }
            Some(&"/usr/sbin/update-ca-certificates") => {
                // As the plain script: name links `<stem>.pem` for the sources `/etc/ca-certificates.conf` lists and every
                // local one, and the bundle from them. Only when it added a name link does it drop dangling links and rehash.
                // A configuration that is missing or empty (`[ ! -s ]`) turns on its fresh mode, as `--fresh` does: it first
                // drops each link into the configured folders, then each link that does not resolve, an alias too.
                let store = self.path("/usr/local/share/ca-certificates");
                let shared = self.path("/usr/share/ca-certificates");
                let links = self.path("/etc/ssl/certs");
                fs::create_dir_all(&links).expect("links");
                let conf = self.path("/etc/ca-certificates.conf");
                if words.contains(&"--fresh") || fs::metadata(&conf).map_or(true, |meta| meta.len() == 0) {
                    for link in fs::read_dir(&links).expect("links") {
                        let link = link.expect("link").path();
                        if fs::read_link(&link).is_ok_and(|target| target.starts_with(&store) || target.starts_with(&shared)) { fs::remove_file(&link).expect("managed link"); }
                    }
                    for link in fs::read_dir(&links).expect("links") {
                        let link = link.expect("link").path();
                        if fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()) && fs::metadata(&link).is_err() { fs::remove_file(&link).expect("link"); }
                    }
                }
                let listed = fs::read_to_string(&conf).unwrap_or_default();
                let mut certs: Vec<_> = listed.lines().filter(|line| !line.is_empty() && !line.starts_with(['#', '!'])).map(|line| shared.join(line)).collect();
                let mut local: Vec<_> = fs::read_dir(&store).expect("store").map(|cert| cert.expect("cert").path()).collect();
                local.sort();
                certs.extend(local);
                let mut bundle = Vec::new();
                let mut added = false;
                // A listed source that is not there is skipped with a warning, as the script does.
                for cert in certs.into_iter().filter(|cert| cert.is_file()) {
                    let name = cert.file_name().expect("name").to_string_lossy().into_owned();
                    if let Some(stem) = name.strip_suffix(".crt").filter(|stem| !stem.starts_with('.')) {
                        let link = links.join(format!("{stem}.pem"));
                        if fs::read_link(&link).ok().as_ref() != Some(&cert) {
                            let _ = fs::remove_file(&link);
                            std::os::unix::fs::symlink(&cert, &link).expect("link");
                            added = true;
                        }
                        bundle.extend_from_slice(&fs::read(&cert).expect("cert"));
                    }
                }
                if added {
                    for link in fs::read_dir(&links).expect("links") {
                        let link = link.expect("link").path();
                        if fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()) && fs::metadata(&link).is_err() { fs::remove_file(&link).expect("stale link"); }
                    }
                    rehash(&links);
                }
                fs::write(links.join("ca-certificates.crt"), bundle).expect("bundle");
                Ok(String::new())
            }
            _ => Ok(String::new()),
        }
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        if let Some((dest, source)) = self.relink.borrow_mut().take() {
            fs::remove_file(&dest).expect("remove the destination");
            fs::hard_link(source, dest).expect("relink");
        }
        Ok(match name {
            "ghost" => return Err("no user ghost".to_owned()),
            "web" => WEB,
            "other" => OTHER_USER,
            _ => me().0,
        })
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        match name {
            "ghost" => Err("no group ghost".to_owned()),
            "team" => Ok(TEAM),
            _ => Ok(me().1),
        }
    }

    fn xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        if self.fail_next_read.replace(false) {
            return Err(std::io::Error::other("scripted read failure"));
        }
        acl::read_xattr(fd, name)
    }

    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        self.sets.set(self.sets.get() + 1);
        if self.fail_set.get() == Some(self.sets.get()) {
            return Err(std::io::Error::other("scripted write failure"));
        }
        acl::write_xattr(fd, name, value)?;
        if self.fail_read_after.get() == Some(self.sets.get()) {
            self.fail_next_read.set(true);
        }
        Ok(())
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.ran.borrow_mut().push(argv.to_vec());
        let [program, dashes, database, key] = argv else { return Err("not a getent call".to_owned()) };
        if (program.as_str(), dashes.as_str()) != ("/usr/bin/getent", "--") {
            return Err("not a fixed getent argv".to_owned());
        }
        Ok(self.getent.borrow().get(&format!("{database} {key}")).cloned().unwrap_or((Some(2), Vec::new())))
    }

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.blobs.get(digest).cloned().ok_or_else(|| "missing".to_owned())
    }
}

fn owner() -> serde_json::Value {
    json!({"user": "someone", "group": "someone", "mode": "0644"})
}

fn apply(fake: &mut Fake, desired: &[u8], from: &[u8], validators: &serde_json::Value) -> Result<u32, Failure> {
    let content = fake.put(desired);
    let input = json!({
        "lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(from), "owner": owner()}],
        "validators": validators,
        "units": [{"unit": "web.service", "load": "reload"}],
    });
    config_apply(fake, &input)
}

fn lock_folder(fake: &Fake) {
    fs::create_dir_all(fake.path("/tmp-lock")).expect("lock folder");
}

#[test]
fn config_apply_writes_validates_and_reloads_then_repeats_without_change() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    assert_eq!(apply(&mut fake, b"new\n", b"old\n", &validators), Ok(1));
    assert_eq!(fake.read("/conf/site.conf"), b"new\n");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o644);
    assert_eq!(fake.ran("validate"), 1);
    assert_eq!(fake.ran("reload"), 1);
    // A repeat finds the desired bytes, changes nothing, and still validates and reloads.
    assert_eq!(apply(&mut fake, b"new\n", b"old\n", &validators), Ok(0));
    assert_eq!(fake.ran("reload"), 2);
    // The lock file is the one the input names.
    assert!(fake.path("/tmp-lock/given.lock").exists());
}

#[test]
fn config_apply_refuses_a_file_that_holds_neither_digest() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"changed by someone else\n");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([])).expect_err("a conflict");
    assert_eq!(failure.code, "owned_revision_conflict");
    assert_eq!(fake.read("/conf/site.conf"), b"changed by someone else\n");
    assert_eq!(fake.ran("reload"), 0);
}

#[test]
fn config_apply_puts_back_the_exact_prior_bytes_when_the_validator_fails() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("/usr/sbin/php-fpm8.4");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([{"kind": "php-fpm", "version": "8.4", "fpm_config": "/conf/fpm.conf", "ini_scan_dir": ["/a", "/b"]}])).expect_err("a failed validation");
    assert_eq!(failure.code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(fake.ran("reload"), 0);
    let argv = fake.ran.borrow().iter().find(|argv| argv.iter().any(|arg| arg == "/usr/sbin/php-fpm8.4")).cloned().expect("the validator ran");
    assert_eq!(argv, strings(&["/usr/bin/env", "PHP_INI_SCAN_DIR=/a:/b", "/usr/sbin/php-fpm8.4", "-t", "--fpm-config", "/conf/fpm.conf"]));
}

#[test]
fn config_apply_rolls_back_and_reloads_the_old_file_when_the_reload_fails() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("web.service");
    let failure = apply(&mut fake, b"new\n", b"old\n", &json!([{"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf/dnsmasq.d", "skip_suffixes": [".dpkg-dist"]}])).expect_err("a failed reload");
    // The unit fails its recovery reload too, and the failure says so.
    assert_eq!(failure.code, "config.restore_failed");
    // The old bytes are back, and the unit loads them again.
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert_eq!(fake.ran("web.service"), 2);
    assert_eq!(fake.ran("/usr/sbin/dnsmasq"), 1);
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/sbin/dnsmasq", "--test", "--conf-file=/conf/dnsmasq.conf", "--conf-dir=/conf/dnsmasq.d,.dpkg-dist"])), "dnsmasq checks the configuration the service loads");
}

#[test]
fn config_apply_refuses_a_validator_outside_the_list_and_a_relative_lock() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    for validator in [json!({"kind": "sh", "command": "true"}), json!({"kind": "caddy", "config": "/x", "user": "web", "argv": ["x"]})] {
        let failure = apply(&mut fake, b"new\n", b"old\n", &json!([validator])).expect_err("an unknown validator");
        assert_eq!(failure.code, "host.input_invalid");
    }
    let content = fake.put(b"new\n");
    let relative = json!({"lock": "given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}]});
    assert_eq!(config_apply(&fake, &relative).expect_err("a relative lock").code, "host.input_invalid");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert!(fake.ran.borrow().is_empty());
}

#[test]
fn config_apply_waits_on_the_lock_the_input_names() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    let held = fs::File::create(fake.path("/tmp-lock/given.lock")).expect("lock file");
    held.lock().expect("held by another writer");
    fs::create_dir_all(fake.path("/conf")).expect("conf folder");
    let content = fake.put(b"new\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}]});
    // The fake's clock does not wait: the real budget elapses through sleep; take a short lock wait through the helper.
    let failure = lock::exclusive(&fake, "/tmp-lock/given.lock", std::time::Duration::from_millis(300)).expect_err("busy");
    assert_eq!(failure.code, "host.lock_busy");
    drop(held);
    assert_eq!(config_apply(&fake, &input), Ok(1));
}

#[test]
fn file_ensure_places_a_file_and_repeats_without_change() {
    let mut fake = Fake::new();
    let content = fake.put(b"hello\n");
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let input = json!({"state": "file", "path": "/srv/a.txt", "content": content, "owner": owner()});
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
    assert_eq!(file_ensure(&fake, &input).expect_err("conflict").code, "owned_revision_conflict");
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
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/srv/../etc"})).expect_err("dots").code, "host.input_invalid");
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
    fs::set_permissions(fake.path("/src/leaf.key"), fs::Permissions::from_mode(0o600)).expect("mode");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(file_ensure(&fake, &input), Ok(1));
    assert_eq!(file_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(fake.read("/src/leaf.key"), b"key\n", "the source is only read");
    assert_eq!(mode_of(&fake, "/src/leaf.key"), 0o600);
}

#[test]
fn file_ensure_from_a_source_repairs_only_the_mode_of_the_same_content() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/dest/leaf.key", b"key\n");
    let before = fs::metadata(fake.path("/dest/leaf.key")).expect("meta").ino();
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(1));
    assert_eq!(mode_of(&fake, "/dest/leaf.key"), 0o600);
    assert_eq!(fs::metadata(fake.path("/dest/leaf.key")).expect("meta").ino(), before, "the same content is not written again");
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(0));
}

#[test]
fn file_ensure_refuses_a_source_with_another_digest_before_writing() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"other\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    let mut input = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    input["source_sha256"] = json!(sha256(b"key\n"));
    assert_eq!(file_ensure(&fake, &input).expect_err("mismatch").code, "file.source_mismatch");
    assert!(!fake.path("/dest/leaf.key").exists());
    input["source_sha256"] = json!("../../etc/shadow");
    assert_eq!(file_ensure(&fake, &input).expect_err("no digest").code, "host.input_invalid");
}

#[test]
fn file_ensure_refuses_a_source_that_is_a_link_missing_or_a_folder() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/src/leaf.key"), fake.path("/src/link.key")).expect("link");
    fs::create_dir_all(fake.path("/src/folder")).expect("folder");
    for (source, code) in [("/src/link.key", "file.source_link"), ("/src/gone.key", "file.source_missing"), ("/src/folder", "file.source_not_file"), ("/src/./leaf.key", "host.input_invalid"), ("src/leaf.key", "host.input_invalid")] {
        assert_eq!(file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600")).expect_err(source).code, code, "{source}");
        assert!(!fake.path("/dest/leaf.key").exists(), "{source}");
    }
    // A source behind a folder the executor cannot enter is unreadable, never missing.
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o000)).expect("seal");
    let unreadable = file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600"));
    fs::set_permissions(fake.path("/src"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(unreadable.expect_err("unreadable").code, "file.ensure_failed");
    }
}

#[test]
fn file_ensure_refuses_a_source_that_is_the_destination() {
    let fake = Fake::new();
    fake.write("/dest/leaf.key", b"key\n");
    fs::hard_link(fake.path("/dest/leaf.key"), fake.path("/dest/hard.key")).expect("hard link");
    for source in ["/dest/leaf.key", "/dest/hard.key"] {
        assert_eq!(file_ensure(&fake, &copy(source, "/dest/leaf.key", "0600")).expect_err(source).code, "file.source_alias", "{source}");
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
        fs::set_permissions(fake.path("/src/leaf.key"), fs::Permissions::from_mode(source_mode)).expect("mode");
        fake.write("/dest/leaf.key", b"other\n");
        *fake.relink.borrow_mut() = Some((fake.path("/dest/leaf.key"), fake.path("/src/leaf.key")));
        assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")).expect_err(case).code, "file.source_alias", "{case}");
        assert!(fake.relink.borrow().is_none(), "{case}: the destination changed between the lookups");
        assert_eq!(mode_of(&fake, "/src/leaf.key"), source_mode, "{case}: the source is never changed");
        assert_eq!(fake.read("/src/leaf.key"), b"key\n", "{case}");
    }
}

#[test]
fn file_ensure_from_a_source_replaces_a_destination_link_and_keeps_the_guard() {
    let fake = Fake::new();
    fake.write("/src/leaf.key", b"key\n");
    fake.write("/elsewhere/target", b"keep\n");
    fs::create_dir_all(fake.path("/dest")).expect("folder");
    std::os::unix::fs::symlink(fake.path("/elsewhere/target"), fake.path("/dest/leaf.key")).expect("link");
    let mut guarded = copy("/src/leaf.key", "/dest/leaf.key", "0600");
    guarded["from_sha256"] = json!(sha256(b"keep\n"));
    assert_eq!(file_ensure(&fake, &guarded).expect_err("a link").code, "file.ensure_failed");
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key")).expect("link").file_type().is_symlink());
    assert_eq!(file_ensure(&fake, &copy("/src/leaf.key", "/dest/leaf.key", "0600")), Ok(1));
    assert!(fs::symlink_metadata(fake.path("/dest/leaf.key")).expect("file").file_type().is_file());
    assert_eq!(fake.read("/dest/leaf.key"), b"key\n");
    assert_eq!(fake.read("/elsewhere/target"), b"keep\n", "the file behind the link is never written");
    assert_eq!(mode_of(&fake, "/elsewhere/target"), 0o640);
    fake.write("/dest/leaf.key", b"someone else\n");
    assert_eq!(file_ensure(&fake, &guarded).expect_err("conflict").code, "owned_revision_conflict");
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
        assert_eq!(file_ensure(&fake, &input).expect_err("one source").code, "host.input_invalid", "{input}");
    }
    assert!(!fake.path("/dest/leaf.key").exists());
}

#[test]
fn dotenv_ensure_sets_the_last_key_and_appends_a_missing_one() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\nAPP_URL=old\nAPP_URL=older\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "APP_URL", "value": "https://x.test"}, {"key": "NEW", "value": "y"}]});
    assert_eq!(dotenv_ensure(&fake, &input), Ok(1));
    assert_eq!(fake.read("/app/.env"), b"A=1\nAPP_URL=old\nAPP_URL=https://x.test\nNEW=y\n");
    assert_eq!(fs::metadata(fake.path("/app/.env")).expect("meta").mode() & 0o7777, 0o640);
    assert_eq!(dotenv_ensure(&fake, &input), Ok(0));
    let missing = json!({"path": "/app/none.env", "user": "u", "values": [{"key": "A", "value": "1"}]});
    assert_eq!(dotenv_ensure(&fake, &missing).expect_err("missing").code, "dotenv.ensure_failed");
}

#[test]
fn unit_ensure_changes_only_what_differs() {
    let fake = Fake::new();
    let input = json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000});
    assert_eq!(unit_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.ran("start") + fake.ran("enable"), 0);
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})), Ok(2));
    assert_eq!(unit_ensure(&fake, &json!({"unit": "--now.service", "enabled": true, "state": "running", "budget_ms": 1000})).expect_err("flag").code, "host.input_invalid");
}

#[test]
fn unit_ensure_fails_when_systemd_cannot_be_read() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = None;
    // An unread unit is no stopped unit (review counterexample: a read error passed as disabled and stopped).
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})).expect_err("unread").code, "unit.ensure_failed");
}

#[test]
fn trust_ensure_rebuilds_the_bundle_only_on_a_change() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let certificate = fake.put(b"-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n");
    let input = json!({"state": "present", "name": "a-root.crt", "certificate": certificate, "owner": {"user": "u", "group": "g", "mode": "0640"}});
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 1);
    assert_eq!(fs::metadata(fake.path("/usr/local/share/ca-certificates/a-root.crt")).expect("cert").mode() & 0o7777, 0o640, "owner and mode come from input");
    // A rebuild that failed left the source without trust: a retry rebuilds (review counterexample: Ok(0)).
    fs::remove_file(fake.path("/etc/ssl/certs/a-root.pem")).expect("trust lost");
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "../x.crt", "certificate": certificate})).expect_err("name").code, "host.input_invalid");
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "a-root.crt", "certificate": certificate})), Ok(1));
    // The plain updater adds no link here, so it sweeps none: the name link dangles (a known follow-up of `absent`).
    assert!(fs::metadata(fake.path("/etc/ssl/certs/a-root.pem")).is_err());
    assert_eq!(trust_ensure(&fake, &json!({"state": "absent", "name": "a-root.crt", "certificate": certificate})), Ok(0));
    // Content openssl does not read never goes in place.
    let junk_text = json!({"state": "present", "name": "c.crt", "certificate": fake.put(b"not pem"), "owner": {"user": "u", "group": "g", "mode": "0644"}});
    assert_eq!(trust_ensure(&fake, &junk_text).expect_err("not a certificate").code, "trust.ensure_failed");
    assert!(!fake.path("/usr/local/share/ca-certificates/c.crt").exists());
}

#[test]
fn probe_waits_for_the_expectation_within_its_budget() {
    let fake = Fake::new();
    fake.answers.borrow_mut().push(("/usr/bin/curl", "{\"a.test\"}".to_owned()));
    let input = json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "lacks": ["\"a.test\""]});
    assert_eq!(probe(&fake, &input).expect_err("still served").code, "http.probe_unmet");
    assert_eq!(probe(&fake, &json!({"url": "http://127.0.0.1:2019/config/", "budget_ms": 600, "contains": ["a.test"]})), Ok(0));
    assert_eq!(probe(&fake, &json!({"url": "file:///etc/shadow", "budget_ms": 1000})).expect_err("scheme").code, "host.input_invalid");
}

#[test]
fn config_apply_replay_after_a_stop_restores_the_prior_state_absence_and_metadata_included() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fs::create_dir_all(fake.path("/conf")).expect("conf");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let stopped = |fake: &Fake, input: &serde_json::Value| {
        *fake.stop.borrow_mut() = Some("validate");
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(fake, input))).is_err());
        *fake.stop.borrow_mut() = None;
        fake.fail.borrow_mut().push("validate");
    };
    // Review counterexample: the first creation stops after install and before validation; the replay must remove it.
    let content = fake.put(b"new\n");
    let created = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}], "validators": validators});
    stopped(&fake, &created);
    assert_eq!(fake.read("/conf/site.conf"), b"new\n", "the stop left the unvalidated file");
    assert_eq!(config_apply(&fake, &created).expect_err("invalid").code, "config.validate_failed");
    assert!(!fake.path("/conf/site.conf").exists(), "the replay restores absence");
    // A change of bytes: the replay restores the rendered-from bytes, never the candidate.
    fake.fail.borrow_mut().clear();
    fake.write("/conf/site.conf", b"old\n");
    fs::set_permissions(fake.path("/conf/site.conf"), fs::Permissions::from_mode(0o644)).expect("mode");
    let changed = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"new\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}], "validators": validators});
    stopped(&fake, &changed);
    assert_eq!(config_apply(&fake, &changed).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    // Review counterexample: a change of metadata only; the replay puts the prior mode back.
    fake.fail.borrow_mut().clear();
    fs::set_permissions(fake.path("/conf/site.conf"), fs::Permissions::from_mode(0o600)).expect("mode");
    let metadata = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"old\n"), "from_sha256": null, "owner": owner()}], "validators": validators});
    stopped(&fake, &metadata);
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o644, "the stop left the new mode");
    assert_eq!(config_apply(&fake, &metadata).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fs::metadata(fake.path("/conf/site.conf")).expect("meta").mode() & 0o7777, 0o600);
    // A run that ends drops its record.
    fake.fail.borrow_mut().clear();
    assert_eq!(config_apply(&fake, &metadata), Ok(1));
    assert!(fs::read_dir(fake.path("/recovery")).expect("recovery").next().is_none());
}

#[test]
fn config_apply_reloads_on_recovery_only_the_units_it_reached() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("first.service");
    let content = fake.put(b"new\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    let failure = config_apply(&fake, &input).expect_err("a failed load");
    assert_eq!(failure.code, "config.restore_failed", "the recovery reload of the failed unit fails too, and says so");
    assert_eq!(fake.ran("second.service"), 0, "a unit the forward pass never reached is not restarted");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
}

#[test]
fn config_apply_refuses_aliases_and_paths_in_another_spelling() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fs::create_dir_all(fake.path("/conf")).expect("conf");
    let content = fake.put(b"x\n");
    let file = |path: &str| json!({"path": path, "content": content.clone(), "from_sha256": null, "owner": owner()});
    for files in [vec![file("/conf/a"), file("/conf/./a")], vec![file("/conf/a"), file("/conf/b/../a")], vec![file("/conf//a")], vec![file("/tmp-lock/given.lock")]] {
        let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": files});
        assert_eq!(config_apply(&fake, &input).expect_err("an alias").code, "host.input_invalid");
    }
    std::os::unix::fs::symlink(fake.path("/conf"), fake.path("/alias")).expect("alias");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [file("/conf/a"), file("/alias/a")]});
    assert_eq!(config_apply(&fake, &input).expect_err("one file by two names").code, "host.input_invalid");
    assert!(!fake.path("/conf/a").exists());
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/.", "recursive": true})).expect_err("root").code, "host.input_invalid");
    assert_eq!(file_ensure(&fake, &json!({"state": "absent", "path": "/", "recursive": true})).expect_err("root").code, "host.input_invalid");
}

#[test]
fn a_blob_must_be_a_digest_whose_bytes_hash_to_it() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv")).expect("folder");
    let traversal = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": "../../etc/shadow"}}, "owner": owner()});
    assert_eq!(file_ensure(&fake, &traversal).expect_err("a path").code, "host.input_invalid");
    let digest = sha256(b"promised");
    fake.blobs.insert(digest.clone(), b"something else".to_vec());
    let swapped = json!({"state": "file", "path": "/srv/a", "content": {"blob": {"sha256": digest}}, "owner": owner()});
    assert_eq!(file_ensure(&fake, &swapped).expect_err("other bytes").code, "host.content_missing");
    assert!(!fake.path("/srv/a").exists());
}

#[test]
fn file_ensure_never_changes_a_folder_through_a_link_and_a_guard_needs_the_file() {
    let mut fake = Fake::new();
    fs::create_dir_all(fake.path("/srv/real")).expect("folder");
    fs::set_permissions(fake.path("/srv/real"), fs::Permissions::from_mode(0o755)).expect("mode");
    std::os::unix::fs::symlink(fake.path("/srv/real"), fake.path("/srv/link")).expect("link");
    let folder = json!({"state": "directory", "path": "/srv/link", "owner": {"user": "u", "group": "g", "mode": "0700"}});
    assert_eq!(file_ensure(&fake, &folder).expect_err("a link").code, "file.ensure_failed");
    assert_eq!(fs::metadata(fake.path("/srv/real")).expect("real").mode() & 0o7777, 0o755, "the folder behind the link keeps its mode");
    // A guard that names rendered-from bytes fails on a missing file (review counterexample: the file was made).
    let content = fake.put(b"hello\n");
    let guarded = json!({"state": "file", "path": "/srv/gone.txt", "content": content, "owner": owner(), "from_sha256": sha256(b"old\n")});
    assert_eq!(file_ensure(&fake, &guarded).expect_err("absent").code, "owned_revision_conflict");
    assert!(!fake.path("/srv/gone.txt").exists());
}

#[test]
fn dotenv_ensure_refuses_a_key_named_twice() {
    let fake = Fake::new();
    fake.write("/app/.env", b"A=1\n");
    let input = json!({"path": "/app/.env", "user": "u", "values": [{"key": "A", "value": "2"}, {"key": "A", "value": "3"}]});
    assert_eq!(dotenv_ensure(&fake, &input).expect_err("conflict").code, "host.input_invalid");
    assert_eq!(fake.read("/app/.env"), b"A=1\n");
}

#[test]
fn probe_passes_the_url_literally_and_refuses_an_answer_after_its_budget() {
    let fake = Fake::new();
    fake.answers.borrow_mut().push(("/usr/bin/curl", "ok".to_owned()));
    assert_eq!(probe(&fake, &json!({"url": "http://127.0.0.1/{a,b}", "budget_ms": 600, "contains": ["ok"]})), Ok(0));
    assert!(fake.ran.borrow().iter().all(|argv| argv.contains(&"--globoff".to_owned())));
    let late = Late { fake, reads: RefCell::new(0) };
    assert_eq!(probe(&late, &json!({"url": "http://127.0.0.1/", "budget_ms": 600, "contains": ["ok"]})).expect_err("late").code, "http.probe_unmet");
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

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.fake.status(seconds, argv)
    }

    fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
        self.fake.blob(digest)
    }

    fn now(&self) -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(u64::from(*self.reads.borrow()) * 3600)
    }
}

#[test]
fn config_apply_checks_dnsmasq_with_the_configuration_it_loads_and_refuses_before_the_restart() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    fake.fail.borrow_mut().push("/usr/sbin/dnsmasq");
    let content = fake.put(b"bad\n");
    let validator = json!({"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf", "skip_suffixes": [".bak"]});
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "validators": [validator], "units": [{"unit": "dnsmasq.service", "load": "restart"}]});
    assert_eq!(config_apply(&fake, &input).expect_err("rejected").code, "config.validate_failed");
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/sbin/dnsmasq", "--test", "--conf-file=/conf/dnsmasq.conf", "--conf-dir=/conf,.bak"])), "the folder the service loads, not the one file");
    assert_eq!(fake.ran("restart"), 0, "a rejected set never restarts the service");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    let comma = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": input["files"].clone(), "validators": [{"kind": "dnsmasq", "conf_file": "/conf/dnsmasq.conf", "conf_dir": "/conf,*.x"}]});
    assert_eq!(config_apply(&fake, &comma).expect_err("an extra list item").code, "host.input_invalid");
}

#[test]
fn config_apply_restores_the_last_usable_state_and_never_deletes_a_file_that_existed() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    // Review counterexample: a file already live with the desired bytes and no rendered-from digest, then a failing validator.
    fake.write("/conf/site.conf", b"live\n");
    fake.fail.borrow_mut().push("validate");
    let content = fake.put(b"live\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": content, "from_sha256": null, "owner": owner()}], "validators": validators});
    assert_eq!(config_apply(&fake, &input).expect_err("invalid").code, "config.validate_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"live\n", "a file that existed before the run is never deleted");
    // Review counterexample: A→B loads, B→C fails, and a replay of A→B must not meet a false conflict.
    fake.fail.borrow_mut().clear();
    fake.write("/conf/site.conf", b"A\n");
    assert_eq!(apply(&mut fake, b"B\n", b"A\n", &validators), Ok(1));
    fake.fail.borrow_mut().push("validate");
    assert_eq!(apply(&mut fake, b"C\n", b"B\n", &validators).expect_err("invalid").code, "config.validate_failed");
    fake.fail.borrow_mut().clear();
    assert_eq!(apply(&mut fake, b"B\n", b"A\n", &validators), Ok(0));
    assert_eq!(fake.read("/conf/site.conf"), b"B\n");
    assert!(fs::read_dir(fake.path("/conf")).expect("folder").all(|entry| !entry.expect("entry").file_name().to_string_lossy().contains("previous")));
}

#[test]
fn scratch_work_never_touches_a_file_the_executor_did_not_create() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/a", b"old\n");
    let from = sha256(b"old\n");
    // Review counterexample: a file under the old backup name, even with the rendered-from bytes, is someone else's.
    let lookalike = format!("/conf/.a.previous-{from}");
    fake.write(&lookalike, b"old\n");
    let partial = format!("/conf/.a.partial-{}", std::process::id());
    fake.write(&partial, b"mine\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/a", "user": "web"}]);
    let one = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/a", "content": fake.put(b"new\n"), "from_sha256": from, "owner": owner()}], "validators": validators});
    fake.fail.borrow_mut().push("validate");
    assert_eq!(config_apply(&fake, &one).expect_err("invalid").code, "config.validate_failed");
    fake.fail.borrow_mut().clear();
    assert_eq!(config_apply(&fake, &one), Ok(1));
    assert_eq!(fake.read(&lookalike), b"old\n");
    assert_eq!(fake.read(&partial), b"mine\n");
    let mut names: Vec<String> = fs::read_dir(fake.path("/conf")).expect("folder").map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    assert_eq!(names, vec![partial.trim_start_matches("/conf/").to_owned(), lookalike.trim_start_matches("/conf/").to_owned(), "a".to_owned()], "nothing else beside the managed file");
    trust_folders(&fake);
    fake.write("/usr/local/share/ca-certificates/.r.crt.candidate", b"mine\n");
    let certificate = fake.put(b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n");
    assert_eq!(trust_ensure(&fake, &json!({"state": "present", "name": "r.crt", "certificate": certificate, "owner": owner()})), Ok(1));
    assert_eq!(fake.read("/usr/local/share/ca-certificates/.r.crt.candidate"), b"mine\n");
}

#[test]
fn trust_ensure_reads_back_the_bundle_and_hash_links_after_rotation_and_removal() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let first = b"-----BEGIN CERTIFICATE-----\nFIRST\n-----END CERTIFICATE-----\n";
    let second = b"-----BEGIN CERTIFICATE-----\nSECOND\n-----END CERTIFICATE-----\n";
    let present = |fake: &mut Fake, bytes: &[u8]| json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
    let bundle = |fake: &Fake| String::from_utf8(fake.read("/etc/ssl/certs/ca-certificates.crt")).expect("text");
    let input = present(&mut fake, first);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    // Review counterexample: a rotation whose rebuild failed left the new file under the old links and the old bundle.
    fake.write("/usr/local/share/ca-certificates/r.crt", second);
    fs::set_permissions(fake.path("/usr/local/share/ca-certificates/r.crt"), fs::Permissions::from_mode(0o644)).expect("mode");
    let input = present(&mut fake, second);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert!(bundle(&fake).contains("SECOND") && !bundle(&fake).contains("FIRST"));
    assert!(fake.path(&format!("/etc/ssl/certs/{}.0", &sha256(second)[..8])).exists(), "the new subject's hash link");
    // Review counterexample: a removal that stopped after the file and its link went, with the bundle still trusting it.
    fs::remove_file(fake.path("/usr/local/share/ca-certificates/r.crt")).expect("file");
    fs::remove_file(fake.path("/etc/ssl/certs/r.pem")).expect("link");
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(second)});
    assert_eq!(trust_ensure(&fake, &absent), Ok(1));
    assert!(!bundle(&fake).contains("SECOND"));
    assert_eq!(trust_ensure(&fake, &absent), Ok(0));
}

/// The fake's subject: the body up to its first `+`, so two certificates can share one; without a `+`, the whole content.
fn subject_hash(bytes: &[u8]) -> String {
    let body = squash_pem(bytes);
    match body.split_once('+') {
        Some((subject, _)) => sha256(subject.as_bytes())[..8].to_owned(),
        None => sha256(bytes)[..8].to_owned(),
    }
}

/// The base64 body of a PEM certificate, without its markers or blank space.
fn squash_pem(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).split_whitespace().collect::<String>().replace("-----BEGINCERTIFICATE-----", "").replace("-----ENDCERTIFICATE-----", "")
}

/// `openssl rehash <folder>`: every hash entry goes, then each certificate file other than the bundle takes the first free
/// index of its subject hash, a duplicate none. Links of other names stay.
fn rehash(links: &Path) {
    for entry in fs::read_dir(links).expect("links") {
        let path = entry.expect("entry").path();
        if is_hash_name(&path.file_name().expect("name").to_string_lossy()) { fs::remove_file(&path).expect("hash link"); }
    }
    let mut files: Vec<_> = fs::read_dir(links).expect("links").map(|entry| entry.expect("entry").path()).filter(|path| path.extension().is_some_and(|ext| ext == "pem")).collect();
    files.sort();
    let mut seen = Vec::new();
    for file in files {
        let Ok(bytes) = fs::read(&file) else { continue };
        if seen.contains(&squash_pem(&bytes)) { continue; }
        seen.push(squash_pem(&bytes));
        let hashed = (0..100).map(|index| links.join(format!("{}.{index}", subject_hash(&bytes)))).find(|link| fs::symlink_metadata(link).is_err()).expect("a free index");
        std::os::unix::fs::symlink(file.file_name().expect("name"), &hashed).expect("hash link");
    }
}

/// A name `openssl rehash` gives: eight hex digits, a dot and an index.
fn is_hash_name(name: &str) -> bool {
    name.split_once('.').is_some_and(|(hash, index)| hash.len() == 8 && hash.chars().all(|c| c.is_ascii_hexdigit()) && !index.is_empty() && index.chars().all(|c| c.is_ascii_digit()))
}

/// Where the fake update first links a certificate by its subject hash.
fn hash_link(fake: &Fake, bytes: &[u8]) -> PathBuf {
    fake.path(&format!("/etc/ssl/certs/{}.0", subject_hash(bytes)))
}

#[test]
fn trust_ensure_converges_the_hash_link_of_a_same_name_rotation() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let a = b"-----BEGIN CERTIFICATE-----\nROOTA\n-----END CERTIFICATE-----\n";
    let b = b"-----BEGIN CERTIFICATE-----\nROOTB\n-----END CERTIFICATE-----\n";
    let other = b"-----BEGIN CERTIFICATE-----\nOTHER\n-----END CERTIFICATE-----\n";
    fake.write("/usr/local/share/ca-certificates/other.crt", other);
    let present = |fake: &mut Fake, bytes: &[u8]| json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
    let bundle = |fake: &Fake| String::from_utf8(fake.read("/etc/ssl/certs/ca-certificates.crt")).expect("text");
    let (to_a, to_b) = (present(&mut fake, a), present(&mut fake, b));
    assert_eq!(trust_ensure(&fake, &to_a), Ok(1));
    let other_link = fs::read_link(hash_link(&fake, other)).expect("the unrelated root's hash link");
    // A→B under the same name: the old hash link goes, the new one comes, and a repeat is a repeat.
    assert_eq!(trust_ensure(&fake, &to_b), Ok(1));
    assert!(hash_link(&fake, b).exists() && fs::symlink_metadata(hash_link(&fake, a)).is_err());
    assert!(bundle(&fake).contains("ROOTB") && !bundle(&fake).contains("ROOTA"));
    let updates = fake.ran("/usr/sbin/update-ca-certificates");
    assert_eq!(trust_ensure(&fake, &to_b), Ok(0));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), updates);
    // B→A.
    assert_eq!(trust_ensure(&fake, &to_a), Ok(1));
    assert!(hash_link(&fake, a).exists() && fs::symlink_metadata(hash_link(&fake, b)).is_err());
    assert_eq!(trust_ensure(&fake, &to_a), Ok(0));
    // The unrelated root keeps its source, name link and hash link.
    assert_eq!(fake.read("/usr/local/share/ca-certificates/other.crt"), other);
    assert_eq!(fs::read_link(fake.path("/etc/ssl/certs/other.pem")).expect("name link"), fake.path("/usr/local/share/ca-certificates/other.crt"));
    assert_eq!(fs::read_link(hash_link(&fake, other)).expect("hash link"), other_link);
}

#[test]
fn trust_ensure_repairs_a_matching_source_without_its_hash_link() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let a = b"-----BEGIN CERTIFICATE-----\nROOTA\n-----END CERTIFICATE-----\n";
    let b = b"-----BEGIN CERTIFICATE-----\nROOTB\n-----END CERTIFICATE-----\n";
    let other = b"-----BEGIN CERTIFICATE-----\nOTHER\n-----END CERTIFICATE-----\n";
    fake.write("/usr/local/share/ca-certificates/other.crt", other);
    fake.write("/usr/local/share/ca-certificates/r.crt", a);
    assert_eq!(fake.run(60, &strings(&["/usr/sbin/update-ca-certificates"])), Ok(String::new()));
    // Another writer rotated the root to B under the same name and ran the plain update: the old hash link stays.
    fake.write("/usr/local/share/ca-certificates/r.crt", b);
    assert_eq!(fake.run(60, &strings(&["/usr/sbin/update-ca-certificates"])), Ok(String::new()));
    assert!(fs::symlink_metadata(hash_link(&fake, a)).is_ok() && fs::symlink_metadata(hash_link(&fake, b)).is_err());
    let other_link = fs::read_link(hash_link(&fake, other)).expect("the unrelated root's hash link");
    let input = json!({"state": "present", "name": "r.crt", "certificate": fake.put(b), "owner": owner()});
    assert_eq!(trust_ensure(&fake, &input), Ok(1), "matching bytes without their hash link are a repair");
    assert!(hash_link(&fake, b).exists() && fs::symlink_metadata(hash_link(&fake, a)).is_err());
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
    assert_eq!(fs::read_link(hash_link(&fake, other)).expect("hash link"), other_link);
    assert!(fake.ran.borrow().iter().any(|argv| argv.get(1).is_some_and(|word| word == "rehash")), "one rehash of the hash entries");
}

/// The local store and the Debian default's configuration: at least one active line, a listed source that may be absent.
fn trust_folders(fake: &Fake) {
    fs::create_dir_all(fake.path("/usr/local/share/ca-certificates")).expect("store");
    fake.write("/etc/ca-certificates.conf", b"# Debian's list of system certificates\nmozilla/Example_Root.crt\n");
}

fn pem(body: &str) -> Vec<u8> {
    format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----\n").into_bytes()
}

/// A trust store whose sources are in place and linked by the plain update.
fn trust_store(sources: &[(&str, &[u8])]) -> Fake {
    let fake = Fake::new();
    trust_folders(&fake);
    for (name, bytes) in sources {
        fake.write(&format!("/usr/local/share/ca-certificates/{name}"), bytes);
        // The mode `owner()` asks for, so only the links can differ.
        fs::set_permissions(fake.path(&format!("/usr/local/share/ca-certificates/{name}")), fs::Permissions::from_mode(0o644)).expect("mode");
    }
    assert_eq!(fake.run(60, &strings(&["/usr/sbin/update-ca-certificates"])), Ok(String::new()));
    fake
}

/// Whether openssl's folder lookup trusts these bytes.
fn looked_up(fake: &Fake, bytes: &[u8]) -> bool {
    fake.write("/probe/c.crt", bytes);
    let folder = fake.path("/etc/ssl/certs").to_string_lossy().into_owned();
    fake.run(30, &strings(&["/usr/bin/openssl", "verify", "-no-CAfile", "-no-CAstore", "-CApath", &folder, "/probe/c.crt"])).is_ok()
}

/// Every link in the trusted folder with its target.
fn links(fake: &Fake) -> BTreeMap<String, PathBuf> {
    fs::read_dir(fake.path("/etc/ssl/certs")).expect("links").map(|entry| entry.expect("entry").path())
        .filter_map(|path| fs::read_link(&path).ok().map(|target| (path.file_name().expect("name").to_string_lossy().into_owned(), target))).collect()
}

fn present_r(fake: &mut Fake, bytes: &[u8]) -> serde_json::Value {
    json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()})
}

#[test]
fn trust_ensure_repairs_a_hash_link_the_lookup_cannot_reach() {
    let b = pem("ROOTB");
    let mut fake = trust_store(&[("r.crt", &b)]);
    // Review counterexample: `.0` missing with B at `.1`; openssl's lookup stops at the gap.
    let hash = subject_hash(&b);
    fs::rename(fake.path(&format!("/etc/ssl/certs/{hash}.0")), fake.path(&format!("/etc/ssl/certs/{hash}.1"))).expect("move");
    assert!(!looked_up(&fake, &b));
    let input = present_r(&mut fake, &b);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert!(looked_up(&fake, &b));
    assert_eq!(links(&fake).get(&format!("{hash}.0")).map(|target| target.as_os_str().to_owned()), Some("r.pem".into()));
    assert!(!links(&fake).contains_key(&format!("{hash}.1")));
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
}

#[test]
fn trust_ensure_finds_its_hash_link_past_ten_same_subject_siblings() {
    let siblings: Vec<(String, Vec<u8>)> = (0..10).map(|index| (format!("s{index}.crt"), pem(&format!("SAME+{index}")))).collect();
    let a = pem("ROOTA");
    let mut sources: Vec<(&str, &[u8])> = siblings.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())).collect();
    sources.push(("t.crt", &a));
    let mut fake = trust_store(&sources);
    let names: Vec<_> = (0..10).map(|index| links(&fake)[&format!("s{index}.pem")].clone()).collect();
    // Review counterexample: the new root shares its subject with ten others, so its hash link is `.10`.
    let b = pem("SAME+T");
    let input = json!({"state": "present", "name": "t.crt", "certificate": fake.put(&b), "owner": owner()});
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(links(&fake).get(&format!("{}.10", subject_hash(&b))).map(|target| target.as_os_str().to_owned()), Some("t.pem".into()));
    assert!(looked_up(&fake, &b) && !looked_up(&fake, &a));
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
    for (index, (_, bytes)) in siblings.iter().enumerate() {
        assert!(looked_up(&fake, bytes), "sibling {index} still trusted");
        assert_eq!(links(&fake)[&format!("s{index}.pem")], names[index]);
    }
}

#[test]
fn trust_ensure_keeps_a_same_subject_root_trusted_when_the_update_fails() {
    // Review counterexamples: A at `.0` with an unrelated same-subject root at `.1`, and an update that fails after the unlink.
    let (a, unrelated, b) = (pem("SUBJ+A"), pem("SUBJ+U"), pem("ROOTB"));
    let mut fake = trust_store(&[("r.crt", &a), ("u.crt", &unrelated)]);
    assert_eq!(links(&fake)[&format!("{}.1", subject_hash(&unrelated))].as_os_str(), "u.pem");
    let before = links(&fake);
    let input = present_r(&mut fake, &b);
    fake.fail.borrow_mut().push("/usr/sbin/update-ca-certificates");
    assert_eq!(trust_ensure(&fake, &input).expect_err("the update fails").code, "trust.ensure_failed");
    assert_eq!(links(&fake), before, "the primitive touches no link itself");
    assert!(looked_up(&fake, &unrelated), "the sibling behind `.0` still verifies");
    fake.fail.borrow_mut().clear();
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert!(looked_up(&fake, &b) && !looked_up(&fake, &a) && looked_up(&fake, &unrelated));
    assert_eq!(links(&fake)["u.pem"], before["u.pem"]);
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
}

#[test]
fn trust_ensure_leaves_another_rotated_source_alone() {
    let (a, b, first, second) = (pem("ROOTA"), pem("ROOTB"), pem("OTHERA"), pem("OTHERB"));
    let mut fake = trust_store(&[("r.crt", &a), ("s.crt", &first)]);
    // Review counterexample: another source rotated independently under its own name; its stale links are not this order's.
    fake.write("/usr/local/share/ca-certificates/s.crt", &second);
    assert_eq!(fake.run(60, &strings(&["/usr/sbin/update-ca-certificates"])), Ok(String::new()));
    let stale = format!("{}.0", subject_hash(&first));
    let before = links(&fake);
    let input = present_r(&mut fake, &b);
    fake.fail.borrow_mut().push("/usr/sbin/update-ca-certificates");
    assert_eq!(trust_ensure(&fake, &input).expect_err("the update fails").code, "trust.ensure_failed");
    assert_eq!(links(&fake), before);
    assert_eq!(links(&fake)[&stale].as_os_str(), "s.pem", "the other source's stale hash link stays");
    fake.fail.borrow_mut().clear();
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    // The rebuild links the other source from its own bytes; its file and name stay.
    assert_eq!(fake.read("/usr/local/share/ca-certificates/s.crt"), second);
    assert_eq!(links(&fake)["s.pem"], before["s.pem"]);
    assert!(looked_up(&fake, &second));
    assert!(looked_up(&fake, &b) && !looked_up(&fake, &a));
}

#[test]
fn trust_ensure_repairs_mode_and_bundle_drift() {
    let b = pem("ROOTB");
    let mut fake = trust_store(&[]);
    let input = present_r(&mut fake, &b);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    fs::set_permissions(fake.path("/usr/local/share/ca-certificates/r.crt"), fs::Permissions::from_mode(0o600)).expect("mode");
    assert_eq!(trust_ensure(&fake, &input), Ok(1), "a mode drift is a change");
    fs::write(fake.path("/etc/ssl/certs/ca-certificates.crt"), pem("ANOTHER")).expect("a bundle without it");
    assert_eq!(trust_ensure(&fake, &input), Ok(1), "a bundle drift is a change");
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
}

#[test]
fn trust_ensure_counts_another_file_that_supplies_the_same_root() {
    // Review counterexample (mm.crt, zz.crt): another local file holds B; the rehash links the first and skips the
    // duplicate, so the named source has no hash link of its own, and the lookup still trusts it.
    let b = pem("ROOTB");
    let mut fake = trust_store(&[("mm.crt", &b)]);
    let input = json!({"state": "present", "name": "zz.crt", "certificate": fake.put(&b), "owner": owner()});
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(links(&fake)[&format!("{}.0", subject_hash(&b))].as_os_str(), "mm.pem");
    assert!(!links(&fake).values().any(|target| target.as_os_str() == "zz.pem"), "the duplicate gets no hash link");
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
}

#[test]
fn trust_ensure_keeps_a_client_alias_through_a_rotation() {
    // Review counterexample: a client's own link in the folder, to its own copy of a root, outlives the rebuild.
    let (a, b, client) = (pem("ROOTA"), pem("ROOTB"), pem("CLIENT"));
    let mut fake = trust_store(&[("r.crt", &a)]);
    fake.write("/opt/client/root.pem", &client);
    std::os::unix::fs::symlink(fake.path("/opt/client/root.pem"), fake.path("/etc/ssl/certs/client-root.pem")).expect("alias");
    let input = present_r(&mut fake, &b);
    assert_eq!(trust_ensure(&fake, &input), Ok(1));
    assert_eq!(links(&fake)["client-root.pem"], fake.path("/opt/client/root.pem"));
    assert!(looked_up(&fake, &b) && !looked_up(&fake, &a) && looked_up(&fake, &client));
    assert_eq!(trust_ensure(&fake, &input), Ok(0));
}

/// The hash entries that resolve to the source under `bytes`' subject hash.
fn entries_of(fake: &Fake, source: &str, bytes: &[u8]) -> Vec<String> {
    let dest = fs::canonicalize(fake.path(source)).expect("source");
    links(fake).keys().filter(|name| name.starts_with(&format!("{}.", subject_hash(bytes))) && fs::canonicalize(fake.path(&format!("/etc/ssl/certs/{name}"))).is_ok_and(|target| target == dest)).cloned().collect()
}

#[test]
fn trust_ensure_drops_the_replaced_roots_hash_entry_both_ways() {
    // Review finding 1: after A→B and B→A, no hash entry of the replaced root resolves to the source. A is the only root.
    let (a, b) = (pem("ROOTA"), pem("ROOTB"));
    let mut fake = trust_store(&[]);
    let (to_a, to_b) = (present_r(&mut fake, &a), present_r(&mut fake, &b));
    assert_eq!(trust_ensure(&fake, &to_a), Ok(1));
    assert_eq!(trust_ensure(&fake, &to_b), Ok(1));
    assert!(entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &a).is_empty() && !entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &b).is_empty());
    assert_eq!(trust_ensure(&fake, &to_b), Ok(0));
    assert_eq!(trust_ensure(&fake, &to_a), Ok(1));
    assert!(entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &b).is_empty() && !entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &a).is_empty());
    assert_eq!(trust_ensure(&fake, &to_a), Ok(0));
    // Another file already supplies B, so the lookup trusts it; the old entry that still resolves to the source is stale.
    let mut fake = trust_store(&[("mm.crt", &b), ("r.crt", &a)]);
    fake.write("/usr/local/share/ca-certificates/r.crt", &b);
    fs::set_permissions(fake.path("/usr/local/share/ca-certificates/r.crt"), fs::Permissions::from_mode(0o644)).expect("mode");
    assert_eq!(entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &a).len(), 1, "the old entry before the order");
    let to_b = present_r(&mut fake, &b);
    assert_eq!(trust_ensure(&fake, &to_b), Ok(1), "a stale entry is a repair");
    assert_eq!(entries_of(&fake, "/usr/local/share/ca-certificates/r.crt", &a), Vec::<String>::new());
    assert_eq!(trust_ensure(&fake, &to_b), Ok(0));
}

/// A group the test's user belongs to besides its primary one, so a test can change a file's group without root.
fn other_group() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("Groups:"))?;
    line.split_whitespace().skip(1).filter_map(|gid| gid.parse().ok()).find(|gid| *gid != me().1)
}

/// Runs first placement, replace, repair, mode drift, bundle drift and owner drift, and checks `alias` after each.
fn alias_survives(alias: &str, target: &Path, fake: &mut Fake) {
    let link = fake.path(&format!("/etc/ssl/certs/{alias}"));
    std::os::unix::fs::symlink(target, &link).expect("alias");
    let held = |fake: &Fake, step: &str| assert_eq!(fs::read_link(fake.path(&format!("/etc/ssl/certs/{alias}"))).ok().as_deref(), Some(target), "{alias} after {step}");
    let (a, b) = (pem("ROOTA"), pem("ROOTB"));
    let (to_a, to_b) = (present_r(fake, &a), present_r(fake, &b));
    let source = fake.path("/usr/local/share/ca-certificates/r.crt");
    assert_eq!(trust_ensure(fake, &to_a), Ok(1));
    held(fake, "first placement");
    assert_eq!(trust_ensure(fake, &to_b), Ok(1));
    held(fake, "replace");
    fs::remove_file(fake.path(&format!("/etc/ssl/certs/{}.0", subject_hash(&b)))).expect("hash entry");
    assert_eq!(trust_ensure(fake, &to_b), Ok(1));
    held(fake, "repair");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).expect("mode");
    assert_eq!(trust_ensure(fake, &to_b), Ok(1));
    held(fake, "mode drift");
    fs::write(fake.path("/etc/ssl/certs/ca-certificates.crt"), pem("ANOTHER")).expect("a bundle without it");
    assert_eq!(trust_ensure(fake, &to_b), Ok(1));
    held(fake, "bundle drift");
    if let Some(gid) = other_group() {
        std::os::unix::fs::chown(&source, None, Some(gid)).expect("group");
        assert_eq!(trust_ensure(fake, &to_b), Ok(1));
        held(fake, "owner drift");
    }
    assert_eq!(trust_ensure(fake, &to_b), Ok(0));
    held(fake, "a repeat");
}

#[test]
fn trust_ensure_keeps_an_alias_to_an_unrelated_source() {
    // Review finding 4: a link of another name straight to an unrelated `.crt`.
    let mut fake = trust_store(&[("u.crt", &pem("UNRELATED"))]);
    let target = fake.path("/usr/local/share/ca-certificates/u.crt");
    alias_survives("u-alias.pem", &target, &mut fake);
    assert!(looked_up(&fake, &pem("UNRELATED")));
}

#[test]
fn trust_ensure_keeps_an_alias_through_a_name_link() {
    // Review finding 4: a link of another name through the source's own `.pem`, in place before the first placement.
    let mut fake = trust_store(&[("u.crt", &pem("UNRELATED"))]);
    alias_survives("r-alias.pem", Path::new("r.pem"), &mut fake);
}

/// An order against a store whose configuration `conf` leaves the updater in its fresh mode: refused before any change.
fn refused_without_a_configuration(conf: Option<&[u8]>) {
    let mut fake = trust_store(&[("r.crt", &pem("ROOTA")), ("u.crt", &pem("UNRELATED"))]);
    std::os::unix::fs::symlink(fake.path("/usr/local/share/ca-certificates/u.crt"), fake.path("/etc/ssl/certs/u-alias.pem")).expect("alias");
    match conf {
        Some(text) => fake.write("/etc/ca-certificates.conf", text),
        None => fs::remove_file(fake.path("/etc/ca-certificates.conf")).expect("conf"),
    }
    let (before, updates) = (links(&fake), fake.ran("/usr/sbin/update-ca-certificates"));
    let b = pem("ROOTB");
    for input in [present_r(&mut fake, &b), json!({"state": "absent", "name": "r.crt", "certificate": fake.put(&pem("ROOTA"))})] {
        assert_eq!(trust_ensure(&fake, &input).expect_err("unsupported").code, "trust.store_unsupported");
    }
    assert_eq!(fake.read("/usr/local/share/ca-certificates/r.crt"), pem("ROOTA"), "the source is not written");
    assert_eq!(links(&fake), before, "the alias and every other link stay");
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), updates, "no update runs");
    let names: Vec<_> = fs::read_dir(fake.path("/usr/local/share/ca-certificates")).expect("store").map(|entry| entry.expect("entry").file_name()).collect();
    assert_eq!(names.len(), 2, "no scratch file either");
    // What the refusal spares: with the file missing or empty, the plain updater on this store drops the alias.
    if conf.is_none_or(<[u8]>::is_empty) {
        assert_eq!(fake.run(60, &strings(&["/usr/sbin/update-ca-certificates"])), Ok(String::new()));
        assert!(fs::symlink_metadata(fake.path("/etc/ssl/certs/u-alias.pem")).is_err(), "the fresh mode drops the alias");
    }
}

#[test]
fn trust_ensure_refuses_a_store_without_its_configuration() {
    // Review finding 4: without the file, the plain updater runs in its fresh mode and drops a client's alias.
    refused_without_a_configuration(None);
}

#[test]
fn trust_ensure_refuses_a_store_whose_configuration_lists_nothing() {
    // An empty file turns on the fresh mode too; one with comments alone lists no certificate either.
    refused_without_a_configuration(Some(b""));
    refused_without_a_configuration(Some(b"# no certificates\n\n"));
}

#[test]
fn trust_ensure_takes_exactly_one_pem_certificate() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let two = b"-----BEGIN CERTIFICATE-----\nONE\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nTWO\n-----END CERTIFICATE-----\n";
    let der = [0x30_u8, 0x82, 0x01, 0x0a, 0x02, 0x82, 0x01, 0x01];
    for bytes in [two.as_slice(), der.as_slice()] {
        let input = json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
        assert_eq!(trust_ensure(&fake, &input).expect_err("not one PEM certificate").code, "trust.ensure_failed");
        assert!(!fake.path("/usr/local/share/ca-certificates/r.crt").exists());
        assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 0);
    }
}

#[test]
fn unit_ensure_never_counts_a_transitional_state_as_the_one_asked_for() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, false));
    // Review counterexample: a notify service stuck `activating` reported running.
    *fake.transition.borrow_mut() = Some("activating");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})).expect_err("still activating").code, "unit.ensure_failed");
    *fake.transition.borrow_mut() = Some("deactivating");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})).expect_err("still deactivating").code, "unit.ensure_failed");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped"})).expect_err("no budget").code, "host.input_invalid");
}

#[test]
fn trust_ensure_takes_the_identity_from_input_and_touches_no_other_trust() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let bytes = b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n";
    let bundle = |fake: &Fake| String::from_utf8(fake.read("/etc/ssl/certs/ca-certificates.crt")).expect("text");
    // Another consumer's working link, outside the store, to a source the system's configuration lists.
    fake.write("/etc/ca-certificates.conf", b"other.crt\n");
    fake.write("/usr/share/ca-certificates/other.crt", b"-----BEGIN CERTIFICATE-----\nOTHER\n-----END CERTIFICATE-----\n");
    fs::create_dir_all(fake.path("/etc/ssl/certs")).expect("links");
    std::os::unix::fs::symlink(fake.path("/usr/share/ca-certificates/other.crt"), fake.path("/etc/ssl/certs/other.pem")).expect("other link");
    // Review counterexample: one certificate under two names; a repeat of either is a repeat.
    let a = json!({"state": "present", "name": "a.crt", "certificate": fake.put(bytes), "owner": owner()});
    let b = json!({"state": "present", "name": "b.crt", "certificate": fake.put(bytes), "owner": owner()});
    assert_eq!(trust_ensure(&fake, &a), Ok(1));
    assert_eq!(trust_ensure(&fake, &b), Ok(1));
    assert_eq!(trust_ensure(&fake, &a), Ok(0));
    assert_eq!(trust_ensure(&fake, &b), Ok(0));
    // Review counterexample: a removal whose update failed; the retry must not answer while the bundle still trusts it.
    for name in ["a.crt", "b.crt"] {
        fs::remove_file(fake.path(&format!("/usr/local/share/ca-certificates/{name}"))).expect("source");
    }
    let absent = json!({"state": "absent", "name": "a.crt", "certificate": fake.put(bytes)});
    assert!(bundle(&fake).contains("CA"));
    assert_eq!(trust_ensure(&fake, &absent), Ok(1));
    assert!(!bundle(&fake).contains("\nCA\n"));
    // Review counterexample: an absent name already gone runs no update, and another consumer's link stays.
    let updates = fake.ran("/usr/sbin/update-ca-certificates");
    assert_eq!(trust_ensure(&fake, &absent), Ok(0));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), updates);
    assert!(fs::metadata(fake.path("/etc/ssl/certs/other.pem")).is_ok(), "the other consumer's trust link stays");
}

#[test]
fn unit_ensure_keeps_its_budget_across_the_whole_action() {
    let fake = Fake::new();
    *fake.unit.borrow_mut() = Some((true, true));
    // Review counterexample: a 20 ms budget is below what a bounded systemctl call can keep.
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 20})).expect_err("below the floor").code, "host.input_invalid");
    assert_eq!(unit_ensure(&fake, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})), Ok(1));
    assert!(fake.ran.borrow().iter().any(|argv| argv == &strings(&["/usr/bin/systemctl", "stop", "--no-block", "web.service"])), "systemctl never waits past the budget");
}

#[test]
fn config_apply_replay_of_the_same_order_restores_and_reloads_the_units_it_reached() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": fake.put(b"new\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    // The run stops while the second unit restarts: the first already loaded the new file.
    *fake.stop.borrow_mut() = Some("second.service");
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(&fake, &input))).is_err());
    *fake.stop.borrow_mut() = None;
    fake.fail.borrow_mut().push("second.service");
    let before = fake.ran("first.service");
    // Review finding 2: the replay restores the prior file and reloads the units the record reached before it applies again.
    assert_eq!(config_apply(&fake, &input).expect_err("the second unit still fails").code, "config.restore_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"old\n");
    assert!(fake.ran("first.service") > before, "the reached unit loads the restored file");
}

#[test]
fn config_apply_refuses_another_order_while_a_record_is_pending() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"old\n");
    let validators = json!([{"kind": "caddy", "config": "/conf/site.conf", "user": "web"}]);
    let first = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"first\n"), "from_sha256": sha256(b"old\n"), "owner": owner()}], "validators": validators});
    *fake.stop.borrow_mut() = Some("validate");
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| config_apply(&fake, &first))).is_err());
    *fake.stop.borrow_mut() = None;
    // Review finding 1: a later writer changed the file; another order must not restore over it.
    fake.write("/conf/site.conf", b"later writer\n");
    let other = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery", "files": [{"path": "/conf/site.conf", "content": fake.put(b"other\n"), "from_sha256": sha256(b"later writer\n"), "owner": owner()}]});
    assert_eq!(config_apply(&fake, &other).expect_err("pending").code, "config.recovery_pending");
    assert_eq!(fake.read("/conf/site.conf"), b"later writer\n");
}

#[test]
fn config_apply_takes_its_recovery_folder_from_the_order() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    let file = json!([{"path": "/conf/site.conf", "content": fake.put(b"x\n"), "from_sha256": null, "owner": owner()}]);
    for input in [
        json!({"lock": "/tmp-lock/given.lock", "files": file}),
        json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "recovery", "files": file}),
        json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/conf", "files": file}),
    ] {
        assert_eq!(config_apply(&fake, &input).expect_err("refused").code, "host.input_invalid");
    }
    assert!(!fake.path("/conf/site.conf").exists());
}

#[test]
fn trust_ensure_removes_only_a_source_that_holds_the_given_certificate() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    fake.write("/usr/local/share/ca-certificates/r.crt", b"-----BEGIN CERTIFICATE-----\nTHEIRS\n-----END CERTIFICATE-----\n");
    // Review finding 5: other bytes under the name are not this certificate's source.
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(b"-----BEGIN CERTIFICATE-----\nOURS\n-----END CERTIFICATE-----\n")});
    assert_eq!(trust_ensure(&fake, &absent).expect_err("mismatch").code, "trust.source_mismatch");
    assert!(fake.read("/usr/local/share/ca-certificates/r.crt").windows(6).any(|window| window == b"THEIRS"));
    assert_eq!(fake.ran("/usr/sbin/update-ca-certificates"), 0);
}

#[test]
fn config_apply_reloads_the_reached_units_when_its_progress_cannot_be_recorded() {
    let mut fake = Fake::new();
    lock_folder(&fake);
    fake.write("/conf/site.conf", b"A\n");
    let input = json!({"lock": "/tmp-lock/given.lock", "recovery_dir": "/recovery",
        "files": [{"path": "/conf/site.conf", "content": fake.put(b"B\n"), "from_sha256": sha256(b"A\n"), "owner": owner()}],
        "units": [{"unit": "first.service", "load": "reload"}, {"unit": "second.service", "load": "restart"}]});
    // Review counterexample: the first unit loads B, then the progress record cannot be written before the second.
    let folder = fake.path("/recovery").join(sha256(b"/tmp-lock/given.lock"));
    *fake.seal.borrow_mut() = Some(("first.service", folder.clone()));
    let failure = config_apply(&fake, &input).expect_err("the record cannot be written");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).expect("unseal");
    assert_eq!(failure.code, "config.write_failed");
    assert_eq!(fake.read("/conf/site.conf"), b"A\n");
    assert_eq!(fake.ran("first.service"), 2, "the reached unit loads the restored file again");
    assert_eq!(fake.ran("second.service"), 0, "a unit the record does not know is never loaded");
}

#[test]
fn trust_ensure_counts_only_a_conclusive_answer_from_the_named_bundle() {
    let mut fake = Fake::new();
    trust_folders(&fake);
    let bytes = b"-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n";
    let present = json!({"state": "present", "name": "r.crt", "certificate": fake.put(bytes), "owner": owner()});
    let absent = json!({"state": "absent", "name": "r.crt", "certificate": fake.put(bytes)});
    assert_eq!(trust_ensure(&fake, &present), Ok(1));
    // Review counterexample 3: the bundle lost the CA while its hash link stays; only the named bundle counts.
    fs::write(fake.path("/etc/ssl/certs/ca-certificates.crt"), pem("ANOTHER")).expect("a bundle without it");
    assert_eq!(trust_ensure(&fake, &present), Ok(1), "a bundle without the CA is not trust");
    // Each verify reads one named store, the bundle or the hash folder, and never openssl's defaults.
    let has = |argv: &Vec<String>, flag: &str| argv.iter().any(|arg| arg == flag);
    assert!(fake.ran.borrow().iter().filter(|argv| has(argv, "verify")).all(|argv| has(argv, "-no-CAstore")
        && ((has(argv, "-no-CApath") && has(argv, "-CAfile")) || (has(argv, "-no-CAfile") && has(argv, "-CApath")))));
    // Review counterexample 2: a verify that times out is no answer, for removal and for its retry.
    fake.fail.borrow_mut().push("verify");
    assert_eq!(trust_ensure(&fake, &absent).expect_err("no answer").code, "trust.ensure_failed");
    assert_eq!(trust_ensure(&fake, &absent).expect_err("still no answer").code, "trust.ensure_failed");
    assert_eq!(trust_ensure(&fake, &present).expect_err("no answer").code, "trust.ensure_failed");
}

#[test]
fn file_read_answers_absent_only_for_a_missing_path() {
    let fake = Fake::new();
    assert_eq!(file_read(&fake, &json!({"path": "/etc/gone.conf"})).expect("absent"), Read::Absent);
    for path in ["etc/app.conf", "/etc/./app.conf", "/etc/../app.conf", "/", "/etc/"] {
        assert_eq!(file_read(&fake, &json!({"path": path})).expect_err(path).code, "host.input_invalid", "{path}");
    }
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf", "content": true})).expect_err("unknown field").code, "host.input_invalid");
}

#[test]
fn file_read_answers_a_files_digest_owner_and_mode_and_a_repeat_answers_the_same() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    fs::set_permissions(fake.path("/etc/app.conf"), fs::Permissions::from_mode(0o4640)).expect("mode");
    let (uid, gid) = me();
    let expected = Read::Present { kind: "file", sha256: Some(sha256(b"listen = 9000\n")), uid, gid, mode: "4640".to_owned() };
    let first = file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read");
    assert_eq!(first, expected);
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("repeat"), first);
    // It changes nothing, and the answer names no content.
    assert_eq!(fake.read("/etc/app.conf"), b"listen = 9000\n");
    assert_eq!(fs::metadata(fake.path("/etc/app.conf")).expect("meta").mode() & 0o7777, 0o4640);
    let wire = serde_json::to_value(&first).expect("json");
    assert_eq!(wire, json!({"state": "present", "type": "file", "sha256": sha256(b"listen = 9000\n"), "uid": uid, "gid": gid, "mode": "4640"}));
    assert_eq!(serde_json::to_value(Read::Absent).expect("json"), json!({"state": "absent"}));
    assert!(fake.ran.borrow().is_empty(), "it runs no command");
}

#[test]
fn file_read_reports_a_link_and_a_folder_as_themselves() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    std::os::unix::fs::symlink(fake.path("/etc/app.conf"), fake.path("/etc/link.conf")).expect("link");
    std::os::unix::fs::symlink(fake.path("/etc/gone.conf"), fake.path("/etc/dangling.conf")).expect("dangling link");
    let (uid, gid) = me();
    for path in ["/etc/link.conf", "/etc/dangling.conf"] {
        // The link itself, never the file it names: no digest, and the link's own mode.
        assert_eq!(file_read(&fake, &json!({"path": path})).expect(path), Read::Present { kind: "symlink", sha256: None, uid, gid, mode: "0777".to_owned() }, "{path}");
    }
    fs::create_dir_all(fake.path("/srv/site")).expect("folder");
    fs::set_permissions(fake.path("/srv/site"), fs::Permissions::from_mode(0o2750)).expect("mode");
    assert_eq!(file_read(&fake, &json!({"path": "/srv/site"})).expect("folder"), Read::Present { kind: "directory", sha256: None, uid, gid, mode: "2750".to_owned() });
}

#[test]
fn file_read_fails_a_read_error_and_never_answers_absent() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // A plain file where a folder must be is a read error, also for root.
    assert_eq!(file_read(&fake, &json!({"path": "/etc/app.conf/child"})).expect_err("not a folder").code, "file.read_failed");
    fs::set_permissions(fake.path("/etc/app.conf"), fs::Permissions::from_mode(0o000)).expect("seal file");
    let unreadable_file = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o000)).expect("seal folder");
    let unreadable_folder = file_read(&fake, &json!({"path": "/etc/app.conf"}));
    let behind_folder = file_read(&fake, &json!({"path": "/etc/gone.conf"}));
    fs::set_permissions(fake.path("/etc"), fs::Permissions::from_mode(0o755)).expect("unseal");
    // Root reads any file and enters any folder; the tests run as a normal user (AGENTS.md).
    if me().0 != 0 {
        assert_eq!(unreadable_file.expect_err("unreadable file").code, "file.read_failed");
        assert_eq!(unreadable_folder.expect_err("unreadable folder").code, "file.read_failed");
        assert_eq!(behind_folder.expect_err("a missing file behind a sealed folder is unknown").code, "file.read_failed");
    }
}

#[test]
fn file_read_leaves_the_access_time_as_it_was() {
    let fake = Fake::new();
    fake.write("/etc/app.conf", b"listen = 9000\n");
    // An access time older than the change time, so relatime would update it on a plain read.
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
    fs::File::options().write(true).open(fake.path("/etc/app.conf")).expect("open").set_times(fs::FileTimes::new().set_accessed(old)).expect("old atime");
    let before = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!(before.atime(), 946_684_800);
    assert!(matches!(file_read(&fake, &json!({"path": "/etc/app.conf"})).expect("read"), Read::Present { kind: "file", .. }));
    let after = fs::symlink_metadata(fake.path("/etc/app.conf")).expect("meta");
    assert_eq!((after.atime(), after.atime_nsec()), (before.atime(), before.atime_nsec()), "the read wrote the access time");
    assert_eq!((after.mtime(), after.mtime_nsec()), (before.mtime(), before.mtime_nsec()));
}

const WEB: u32 = 40_001;
const OTHER_USER: u32 = 40_002;
const TEAM: u32 = 40_003;
const NONE: u32 = u32::MAX;

/// A path's list as `(tag, id, perm)`, read straight from its attribute: `None` when it has none.
fn listed(fake: &Fake, path: &str, attribute: &str) -> Option<Vec<(u16, u32, u16)>> {
    let file = fs::File::open(fake.path(path)).expect("open");
    let bytes = acl::read_xattr(std::os::fd::AsFd::as_fd(&file), attribute).expect("read")?;
    assert_eq!(bytes[..4], [2, 0, 0, 0], "version 2");
    Some(bytes[4..].chunks(8).map(|entry| (u16::from_le_bytes([entry[0], entry[1]]), u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]), u16::from_le_bytes([entry[2], entry[3]]))).collect())
}

/// Writes a path's list from `(tag, id, perm)` entries, encoded here by hand.
fn put(fake: &Fake, path: &str, attribute: &str, entries: &[(u16, u32, u16)]) {
    let mut bytes = vec![2, 0, 0, 0];
    for (tag, id, perm) in entries {
        bytes.extend(tag.to_le_bytes());
        bytes.extend(perm.to_le_bytes());
        bytes.extend(id.to_le_bytes());
    }
    let file = fs::File::open(fake.path(path)).expect("open");
    acl::write_xattr(std::os::fd::AsFd::as_fd(&file), attribute, Some(&bytes)).expect("write");
}

/// What each path of `paths` holds: both lists and the mode.
type Entries = Option<Vec<(u16, u32, u16)>>;

fn snapshot(fake: &Fake, paths: &[&str]) -> Vec<(Entries, Entries, u32)> {
    paths.iter().map(|path| (listed(fake, path, acl::ACCESS), fs::metadata(fake.path(path)).expect("meta").is_dir().then(|| listed(fake, path, acl::DEFAULT)).flatten(), mode_of(fake, path))).collect()
}

fn changes(acl: Result<Acl, Failure>) -> u32 {
    acl.expect("applied").changes
}

/// A folder tree: `/srv/app` with `a/b`, a plain file, an executable and a file in the deepest folder, all 0755 or 0644.
fn app_tree(fake: &Fake) -> Vec<&'static str> {
    fs::create_dir_all(fake.path("/srv/app/a/b")).expect("folders");
    for (path, mode) in [("/srv/app/top.txt", 0o644), ("/srv/app/a/run.sh", 0o755), ("/srv/app/a/b/file", 0o644)] {
        fs::write(fake.path(path), "x").expect("file");
        fs::set_permissions(fake.path(path), fs::Permissions::from_mode(mode)).expect("mode");
    }
    for folder in ["/srv/app", "/srv/app/a", "/srv/app/a/b"] {
        fs::set_permissions(fake.path(folder), fs::Permissions::from_mode(0o755)).expect("mode");
    }
    vec!["/srv/app", "/srv/app/a", "/srv/app/a/b", "/srv/app/top.txt", "/srv/app/a/run.sh", "/srv/app/a/b/file"]
}

#[test]
fn acl_ensure_path_scope_sets_one_entry_on_one_path_and_repeats_with_zero() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-x"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { changes: 1, skipped_mounts: 0, skipped_hard_links: 0 }));
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 5), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]));
    assert!(paths[1..].iter().all(|path| listed(&fake, path, acl::ACCESS).is_none()), "nothing below the path changes");
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/missing", "user": "web", "perms": "r-x", "optional": true}))), 0);
    for bad in [json!({"path": "/srv/app", "user": "web", "perms": "rwxa"}), json!({"path": "/srv/app", "user": "web", "group": "team", "perms": "r-x"}), json!({"path": "/srv/app", "perms": "r-x"}), json!({"path": "/srv/app", "user": "web", "perms": "r-x", "run_as": "app"}), json!({"path": "/srv/app", "user": "web", "perms": "r-x", "scope": "recursive"})] {
        assert_eq!(acl_ensure(&fake, &bad).expect_err("invalid").code, "host.input_invalid", "{bad}");
    }
}

#[test]
fn acl_ensure_compares_exact_effective_permissions() {
    let fake = Fake::new();
    app_tree(&fake);
    // `--x` is not `---`, and a mask that cuts the entry is a difference too.
    put(&fake, "/srv/app/top.txt", acl::ACCESS, &[(1, NONE, 6), (2, WEB, 1), (4, NONE, 4), (0x10, NONE, 1), (0x20, NONE, 4)]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/top.txt", "user": "web", "perms": "---"}))), 1);
    put(&fake, "/srv/app/a", acl::ACCESS, &[(1, NONE, 7), (2, WEB, 5), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 5)]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/a", "user": "web", "perms": "r-x"}))), 1);
    assert_eq!(listed(&fake, "/srv/app/a", acl::ACCESS), Some(vec![(1, NONE, 7), (2, WEB, 5), (4, NONE, 4), (0x10, NONE, 5), (0x20, NONE, 5)]));
    // `X` is search on a folder and an executable, nothing on a plain file.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/a/b/file", "user": "web", "perms": "r-X"}))), 1);
    assert_eq!(listed(&fake, "/srv/app/a/b/file", acl::ACCESS).expect("acl")[1], (2, WEB, 4));
}

#[test]
fn acl_ensure_path_scope_refuses_a_mask_that_widens_another_entry() {
    let fake = Fake::new();
    app_tree(&fake);
    let start = [(1, NONE, 7), (2, OTHER_USER, 6), (4, NONE, 4), (0x10, NONE, 4), (0x20, NONE, 5)];
    put(&fake, "/srv/app", acl::ACCESS, &start);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "r--"}))), 1);
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS).expect("acl")[4], (0x10, NONE, 4), "the mask stays");
    put(&fake, "/srv/app", acl::ACCESS, &start);
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rw-"})).expect_err("would widen").code, "acl.ensure_failed");
    assert_eq!(listed(&fake, "/srv/app", acl::ACCESS), Some(start.to_vec()));
}

#[test]
fn acl_ensure_tree_converges_one_entry_on_every_folder_and_file() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { changes: 6, skipped_mounts: 0, skipped_hard_links: 0 }));
    for path in &paths {
        let search = !["/srv/app/top.txt", "/srv/app/a/b/file"].contains(path);
        assert_eq!(listed(&fake, path, acl::ACCESS).expect("acl")[1], (2, WEB, if search { 5 } else { 4 }), "{path}");
    }
    assert_eq!(changes(acl_ensure(&fake, &input)), 0, "a repeat changes nothing");
    put(&fake, "/srv/app/a/b", acl::ACCESS, &[(1, NONE, 7), (2, WEB, 7), (4, NONE, 5), (0x10, NONE, 7), (0x20, NONE, 5)]);
    assert_eq!(changes(acl_ensure(&fake, &input)), 1, "only the drifted path changes");
}

#[test]
fn acl_ensure_tree_takes_a_group_subject_for_access_and_default_entries() {
    let fake = Fake::new();
    app_tree(&fake);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "group": "team", "perms": "r-X", "scope": "tree"}))), 6);
    assert_eq!(listed(&fake, "/srv/app/top.txt", acl::ACCESS), Some(vec![(1, NONE, 6), (4, NONE, 4), (8, TEAM, 4), (0x10, NONE, 4), (0x20, NONE, 4)]));
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "group": "team", "perms": "r-x", "default": true, "scope": "tree"}))), 3);
    assert_eq!(listed(&fake, "/srv/app/a", acl::DEFAULT), Some(vec![(1, NONE, 7), (4, NONE, 5), (8, TEAM, 5), (0x10, NONE, 5), (0x20, NONE, 5)]));
}

#[test]
fn acl_ensure_tree_skips_links_and_never_follows_them() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/outside/deep")).expect("outside");
    fs::write(fake.path("/outside/secret"), "s").expect("secret");
    std::os::unix::fs::symlink(fake.path("/outside"), fake.path("/srv/app/to-folder")).expect("link");
    std::os::unix::fs::symlink(fake.path("/outside/secret"), fake.path("/srv/app/a/to-file")).expect("link");
    std::os::unix::fs::symlink("../../outside", fake.path("/srv/app/a/relative")).expect("link");
    std::os::unix::fs::symlink("/", fake.path("/srv/app/to-root")).expect("link");
    let outside = snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]);
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rwX", "scope": "tree"}))), 6, "four links skipped");
    assert_eq!(snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]), outside, "nothing a link points to changes");
    // A root that is a link is skipped; a link among the root's ancestors refuses.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder", "user": "web", "perms": "rwX", "scope": "tree"}))), 0);
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder/deep", "user": "web", "perms": "rwX", "scope": "tree"})).expect_err("ancestor link").code, "acl.ensure_failed");
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/to-folder/deep", "user": "web", "perms": "rwX"})).expect_err("ancestor link").code, "acl.ensure_failed");
    assert_eq!(snapshot(&fake, &["/outside", "/outside/deep", "/outside/secret"]), outside);
}

#[test]
fn acl_ensure_tree_refuses_the_root_its_aliases_and_a_plain_file() {
    let fake = Fake::new();
    app_tree(&fake);
    for root in ["/", "//", "/.", "/..", "/./", "/srv/..", "/srv/../", "/srv/./..", "srv", ""] {
        assert_eq!(acl_ensure(&fake, &json!({"path": root, "user": "web", "perms": "r-x", "scope": "tree"})).expect_err(root).code, "host.input_invalid", "{root}");
    }
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app/top.txt", "user": "web", "perms": "r-x", "scope": "tree"})).expect_err("file").code, "host.input_invalid");
    assert!(listed(&fake, "/srv/app/top.txt", acl::ACCESS).is_none());
}

#[test]
fn acl_ensure_tree_grant_may_widen_the_mask_but_never_owner_or_other_bits() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    for path in &paths {
        put(&fake, path, acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 6), (4, NONE, 4), (8, TEAM, 5), (0x10, NONE, 4), (0x20, NONE, 1)]);
    }
    let before: Vec<u32> = paths.iter().map(|path| mode_of(&fake, path)).collect();
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rw-", "scope": "tree"}))), 6);
    for (path, mode) in paths.iter().zip(before) {
        let held = listed(&fake, path, acl::ACCESS).expect("acl");
        // As `setfacl -R -m` does, the mask widens so the entry takes effect; every other entry keeps its own bits.
        assert_eq!(held, vec![(1, NONE, 7), (2, WEB, 6), (2, OTHER_USER, 6), (4, NONE, 4), (8, TEAM, 5), (0x10, NONE, 6), (0x20, NONE, 1)], "{path}");
        assert_eq!(mode_of(&fake, path) & 0o7707, mode & 0o7707, "{path}: owner and other bits");
    }
}

#[test]
fn acl_ensure_tree_sets_a_default_entry_on_folders_only() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "---", "default": true, "scope": "tree"});
    assert_eq!(changes(acl_ensure(&fake, &input)), 3, "three folders, no file");
    for folder in &paths[..3] {
        // The first default entry seeds the default list from the access list.
        assert_eq!(listed(&fake, folder, acl::DEFAULT), Some(vec![(1, NONE, 7), (2, WEB, 0), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]), "{folder}");
        assert!(listed(&fake, folder, acl::ACCESS).is_none(), "{folder}: no access entry");
    }
    assert!(paths[3..].iter().all(|file| listed(&fake, file, acl::ACCESS).is_none()));
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    // The access entry of the same tree reaches the files too and leaves the default lists as they are.
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "---", "scope": "tree"}))), 6);
    assert_eq!(listed(&fake, "/srv/app/a", acl::DEFAULT).expect("default")[1], (2, WEB, 0));
}

#[test]
fn acl_ensure_tree_rolls_every_change_back_when_a_read_fails() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    fs::create_dir_all(fake.path("/srv/app/z-closed/inner")).expect("closed");
    let before = snapshot(&fake, &paths);
    fs::set_permissions(fake.path("/srv/app/z-closed"), fs::Permissions::from_mode(0o000)).expect("close");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-x", "scope": "tree", "optional": true});
    let failure = acl_ensure(&fake, &input).expect_err("unreadable folder");
    fs::set_permissions(fake.path("/srv/app/z-closed"), fs::Permissions::from_mode(0o755)).expect("open");
    assert_eq!(failure.code, "acl.ensure_failed");
    assert!(failure.detail.contains("/srv/app/z-closed"), "{}", failure.detail);
    assert_eq!(snapshot(&fake, &paths), before, "the paths written before the failure are put back");
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/none", "user": "web", "perms": "r-x", "scope": "tree"})).expect_err("missing").code, "acl.ensure_failed");
}

#[test]
fn acl_ensure_tree_rolls_back_a_failed_write_and_a_failed_read_back() {
    let fake = Fake::new();
    let paths = app_tree(&fake);
    put(&fake, "/srv/app/a", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 4), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]);
    let before = snapshot(&fake, &paths);
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r-X", "scope": "tree"});
    fake.fail_set.set(Some(4));
    assert_eq!(acl_ensure(&fake, &input).expect_err("write").code, "acl.ensure_failed");
    assert_eq!(snapshot(&fake, &paths), before, "a failed write leaves no write behind");
    fake.fail_set.set(None);
    fake.sets.set(0);
    fake.fail_read_after.set(Some(5));
    let failure = acl_ensure(&fake, &input).expect_err("read-back");
    assert_eq!(failure.code, "acl.ensure_failed");
    assert!(failure.detail.contains("scripted read failure"), "{}", failure.detail);
    assert_eq!(snapshot(&fake, &paths), before, "a failed read-back leaves no write behind");
    fake.fail_read_after.set(None);
    assert_eq!(changes(acl_ensure(&fake, &input)), 6);
}

#[test]
fn acl_ensure_tree_leaves_hard_linked_files_and_keeps_raw_names() {
    let fake = Fake::new();
    app_tree(&fake);
    fs::create_dir_all(fake.path("/outside")).expect("outside");
    fs::write(fake.path("/outside/shared"), "s").expect("shared");
    fs::hard_link(fake.path("/outside/shared"), fake.path("/srv/app/shared")).expect("hard link");
    let raw = fake.path("/srv/app").join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    fs::write(&raw, "x").expect("non-UTF-8 name");
    fs::write(fake.path("/srv/app/back\\slash"), "x").expect("backslash name");
    let input = json!({"path": "/srv/app", "user": "web", "perms": "r--", "scope": "tree"});
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { changes: 8, skipped_mounts: 0, skipped_hard_links: 1 }));
    assert!(listed(&fake, "/outside/shared", acl::ACCESS).is_none(), "a file with a name outside the tree is left as it is");
    let file = fs::File::open(&raw).expect("open");
    assert!(acl::read_xattr(std::os::fd::AsFd::as_fd(&file), acl::ACCESS).expect("read").is_some());
    assert!(listed(&fake, "/srv/app/back\\slash", acl::ACCESS).is_some());
    assert_eq!(acl_ensure(&fake, &input), Ok(Acl { changes: 0, skipped_mounts: 0, skipped_hard_links: 1 }));
}

#[test]
fn acl_ensure_tree_walks_a_large_tree_in_bounded_time() {
    let fake = Fake::new();
    for folder in 0..40 {
        fs::create_dir_all(fake.path(&format!("/srv/big/d{folder}/e"))).expect("folder");
        for file in 0..50 {
            fs::write(fake.path(&format!("/srv/big/d{folder}/e/f{file}")), "x").expect("file");
        }
    }
    // Each changed path holds its descriptor until the order ends: raise the default soft limit of 1,024 to the hard limit.
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    rustix::process::setrlimit(rustix::process::Resource::Nofile, rustix::process::Rlimit { current: limit.maximum, maximum: limit.maximum }).expect("raise the open-file limit");
    let input = json!({"path": "/srv/big", "user": "web", "perms": "r-X", "scope": "tree"});
    let start = std::time::Instant::now();
    assert_eq!(changes(acl_ensure(&fake, &input)), 1 + 80 + 2000);
    assert_eq!(changes(acl_ensure(&fake, &input)), 0);
    assert!(start.elapsed() < std::time::Duration::from_secs(10), "{:?}", start.elapsed());
}

#[test]
fn acl_ensure_leaves_a_no_op_order_without_resolving_its_subject() {
    let fake = Fake::new();
    app_tree(&fake);
    std::os::unix::fs::symlink(fake.path("/srv/app"), fake.path("/srv/link")).expect("link");
    // `ghost` resolves to no account: these orders answer 0 because they never look it up.
    for (input, what) in [
        (json!({"path": "/srv/missing", "user": "ghost", "perms": "r-x", "optional": true}), "an optional missing path"),
        (json!({"path": "/srv/missing", "group": "ghost", "perms": "r-x", "optional": true, "scope": "tree"}), "an optional missing tree"),
        (json!({"path": "/srv/link", "user": "ghost", "perms": "r-x"}), "a final link"),
        (json!({"path": "/srv/link", "user": "ghost", "perms": "r-x", "scope": "tree"}), "a final link as a tree root"),
        (json!({"path": "/srv/app/top.txt", "user": "ghost", "perms": "r-x", "default": true}), "a default entry on a file"),
    ] {
        assert_eq!(changes(acl_ensure(&fake, &input)), 0, "{what}");
    }
    // A path the entry applies to looks the subject up, and an unknown one fails.
    assert_eq!(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "ghost", "perms": "r-x"})).expect_err("unknown").code, "acl.ensure_failed");
}

#[test]
fn acl_ensure_path_scope_sets_the_access_entry_on_fifos_sockets_and_closed_files() {
    let fake = Fake::new();
    app_tree(&fake);
    let status = std::process::Command::new("mkfifo").arg(fake.path("/srv/app/pipe")).status().expect("mkfifo");
    assert!(status.success(), "mkfifo");
    let _socket = std::os::unix::net::UnixListener::bind(fake.path("/srv/app/sock")).expect("socket");
    fs::set_permissions(fake.path("/srv/app/sock"), fs::Permissions::from_mode(0o644)).expect("socket mode");
    fs::write(fake.path("/srv/app/closed"), "x").expect("file");
    fs::set_permissions(fake.path("/srv/app/closed"), fs::Permissions::from_mode(0o000)).expect("mode 0000");
    for path in ["/srv/app/pipe", "/srv/app/sock", "/srv/app/closed"] {
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-X"}))), 1, "{path}");
        let bytes = raw(&fake, path);
        assert_eq!((u16::from_le_bytes([bytes[12], bytes[13]]), u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]), u16::from_le_bytes([bytes[14], bytes[15]])), (2, WEB, 4), "{path}");
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-X"}))), 0, "{path}: a repeat");
        assert_eq!(changes(acl_ensure(&fake, &json!({"path": path, "user": "web", "perms": "r-x", "default": true}))), 0, "{path}: no default list");
    }
    // The tree scope still converges folders and plain files only, and never opens a FIFO or a socket.
    let before = (raw(&fake, "/srv/app/pipe"), raw(&fake, "/srv/app/sock"));
    assert_eq!(changes(acl_ensure(&fake, &json!({"path": "/srv/app", "user": "web", "perms": "rwX", "scope": "tree"}))), 7);
    assert_eq!((raw(&fake, "/srv/app/pipe"), raw(&fake, "/srv/app/sock")), before);
}

/// A path's access attribute as bytes, read through an `O_PATH` descriptor, so a FIFO, socket or closed file reads too.
fn raw(fake: &Fake, path: &str) -> Vec<u8> {
    let fd = rustix::fs::open(fake.path(path), rustix::fs::OFlags::PATH | rustix::fs::OFlags::NOFOLLOW, rustix::fs::Mode::empty()).expect("open");
    acl::read_xattr(std::os::fd::AsFd::as_fd(&fd), acl::ACCESS).expect("read").expect("an access list")
}

#[test]
fn acl_ensure_keeps_prior_lists_in_buffers_of_their_exact_size() {
    let fake = Fake::new();
    app_tree(&fake);
    put(&fake, "/srv/app", acl::ACCESS, &[(1, NONE, 7), (2, OTHER_USER, 5), (4, NONE, 5), (0x10, NONE, 5), (0x20, NONE, 5)]);
    let bytes = raw(&fake, "/srv/app");
    assert_eq!((bytes.len(), bytes.capacity()), (4 + 5 * 8, 4 + 5 * 8), "a rollback holds the list's own bytes, not a 64 KiB buffer");
    let file = fs::File::open(fake.path("/srv/app")).expect("open");
    let read = acl::read_xattr(std::os::fd::AsFd::as_fd(&file), acl::ACCESS).expect("read").expect("list");
    assert_eq!(read.capacity(), read.len());
}

/// An account database as `getent` answers it: an ordinary user, and www-data, whose home is not below /home.
fn accounts() -> Fake {
    let fake = Fake::new();
    for (database, key, line) in [
        ("passwd", "alice", "alice:x:1000:1000:Alice:/home/alice:/bin/bash"),
        ("passwd", "www-data", "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin"),
        ("group", "1000", "alice:x:1000:"),
        ("group", "33", "www-data:x:33:caddy"),
    ] {
        fake.answer(database, key, Some(0), format!("{line}\n").as_bytes());
    }
    fake
}

impl Fake {
    fn answer(&self, database: &str, key: &str, code: Option<i32>, out: &[u8]) {
        self.getent.borrow_mut().insert(format!("{database} {key}"), (code, out.to_vec()));
    }
}

#[test]
fn account_read_answers_an_existing_users_ids_primary_group_and_home() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "alice"})).expect("read");
    assert_eq!(read, Account::Present { user: "alice".to_owned(), uid: 1000, gid: 1000, group: "alice".to_owned(), home: "/home/alice".to_owned() });
    // The answer holds the ids, the group's name and the home, and nothing else: no password and no shadow data.
    assert_eq!(serde_json::to_value(&read).expect("json"), json!({"state": "present", "user": "alice", "uid": 1000, "gid": 1000, "group": "alice", "home": "/home/alice"}));
    // Two fixed getent calls with `--` first; only the checked name and the gid it read are arguments.
    assert_eq!(*fake.ran.borrow(), [strings(&["/usr/bin/getent", "--", "passwd", "alice"]), strings(&["/usr/bin/getent", "--", "group", "1000"])]);
}

#[test]
fn account_read_answers_the_home_nss_holds() {
    let fake = accounts();
    assert_eq!(account_read(&fake, &json!({"user": "www-data"})).expect("read"), Account::Present { user: "www-data".to_owned(), uid: 33, gid: 33, group: "www-data".to_owned(), home: "/var/www".to_owned() });
}

#[test]
fn account_read_answers_absent_only_when_getent_passwd_has_no_such_user() {
    let fake = accounts();
    let read = account_read(&fake, &json!({"user": "nobody-here"})).expect("absent");
    assert_eq!(read, Account::Absent);
    assert_eq!(serde_json::to_value(read).expect("json"), json!({"state": "absent"}));
    assert_eq!(*fake.ran.borrow(), [strings(&["/usr/bin/getent", "--", "passwd", "nobody-here"])]);
}

#[test]
fn account_read_takes_only_a_user_object() {
    let fake = accounts();
    for user in ["", "Alice", "al ice", "../root", "a\0b", "-alice", "--help", "a:b", "a234567890123456789012345678901234"] {
        assert_eq!(account_read(&fake, &json!({"user": user})).expect_err(user).code, "host.input_invalid", "{user}");
    }
    for input in [json!({"user": "alice", "shadow": true}), json!({}), json!(["www-data"]), json!("www-data"), json!({"user": 33})] {
        assert_eq!(account_read(&fake, &input).expect_err("not a user object").code, "host.input_invalid", "{input}");
    }
    assert!(fake.ran.borrow().is_empty(), "a refused input runs nothing");
}

#[test]
fn account_read_fails_a_primary_group_nss_cannot_resolve() {
    let fake = accounts();
    fake.answer("group", "1000", Some(2), b"");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("no primary group").code, "account.read_failed");
}

#[test]
fn account_read_fails_every_other_getent_answer_and_never_answers_absent() {
    // 1: a bad argument; 3: enumeration unsupported; 124: the time limit; 127: no getent; None: killed by a signal.
    for code in [Some(1), Some(3), Some(124), Some(127), None] {
        let fake = accounts();
        fake.answer("passwd", "alice", code, b"");
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("passwd").code, "account.read_failed", "{code:?}");
        let fake = accounts();
        fake.answer("group", "1000", code, b"");
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("group").code, "account.read_failed", "{code:?}");
    }
}

#[test]
fn account_read_fails_a_line_it_cannot_parse() {
    for line in ["", "garbage\n", "alice:x:1000:1000:Alice:/home/alice\n", "alice:x:1000:1000:A:/home/alice:/bin/sh:extra\n", "alice:x:-1:1000::/home/alice:/bin/sh\n",
        "alice:x:1000:abc::/home/alice:/bin/sh\n", ":x:1000:1000::/home/alice:/bin/sh\n", "alice:x:1000:1000::/home/alice:/bin/sh\nalice:x:1001:1001::/home/a:/bin/sh\n"] {
        let fake = accounts();
        fake.answer("passwd", "alice", Some(0), line.as_bytes());
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err(line).code, "account.read_failed", "{line}");
    }
    for line in ["", "alice\n", "alice:x:1001:\n", ":x:1000:\n", "alice:x:1000\n"] {
        let fake = accounts();
        fake.answer("group", "1000", Some(0), line.as_bytes());
        assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err(line).code, "account.read_failed", "{line}");
    }
}

#[test]
fn account_read_answers_the_canonical_name_nss_resolves() {
    // A source such as sss or LDAP may resolve an alias or a case-folded name to its canonical account.
    let fake = accounts();
    fake.answer("passwd", "alice-ad", Some(0), b"alice:x:1000:1000:Alice:/home/alice:/bin/bash\n");
    let read = account_read(&fake, &json!({"user": "alice-ad"})).expect("read");
    assert_eq!(read, Account::Present { user: "alice".to_owned(), uid: 1000, gid: 1000, group: "alice".to_owned(), home: "/home/alice".to_owned() });
}

#[test]
fn account_read_fails_bytes_that_are_not_utf8_and_never_changes_them() {
    let fake = accounts();
    fake.answer("passwd", "alice", Some(0), b"alice:x:1000:1000::/home/al\xffice:/bin/sh\n");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("home").code, "account.read_failed");
    let fake = accounts();
    fake.answer("group", "1000", Some(0), b"al\xe9ice:x:1000:\n");
    assert_eq!(account_read(&fake, &json!({"user": "alice"})).expect_err("group").code, "account.read_failed");
    // Valid UTF-8 beyond ASCII passes unchanged.
    let fake = accounts();
    fake.answer("passwd", "alice", Some(0), "alice:x:1000:1000::/home/ali\u{e7}e:/bin/sh\n".as_bytes());
    assert!(matches!(account_read(&fake, &json!({"user": "alice"})).expect("read"), Account::Present { home, .. } if home == "/home/ali\u{e7}e"));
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
        (output.status.code(), String::from_utf8(output.stdout).expect("utf-8"))
    };
    for posix in [false, true] {
        let (code, out) = run(&account::getent_argv("passwd", "root"), posix);
        assert_eq!(code, Some(0), "posix {posix}");
        assert_eq!(out.lines().collect::<Vec<_>>().len(), 1, "posix {posix}: {out}");
        assert!(out.starts_with("root:"), "posix {posix}: {out}");
    }
    // The argv with `--` after the database reads `--` as a second key under POSIXLY_CORRECT, and exits 2.
    assert_eq!(run(&strings(&["/usr/bin/getent", "passwd", "--", "root"]), true).0, Some(2));
}

#[test]
fn account_read_repeated_answers_the_same() {
    let fake = accounts();
    for user in ["alice", "www-data", "nobody-here"] {
        let first = account_read(&fake, &json!({"user": user})).expect(user);
        assert_eq!(account_read(&fake, &json!({"user": user})).expect(user), first, "{user}");
    }
}

#[test]
fn account_read_reads_the_hosts_own_account_database() {
    // The Node's system, through the real getent: root's home is /root, not /home/root.
    let system = NodeSystem::new("/nonexistent");
    assert_eq!(account_read(&system, &json!({"user": "root"})).expect("root"), Account::Present { user: "root".to_owned(), uid: 0, gid: 0, group: "root".to_owned(), home: "/root".to_owned() });
    assert_eq!(account_read(&system, &json!({"user": "no-such-user-here"})).expect("absent"), Account::Absent);
}

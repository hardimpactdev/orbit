//! `file.ensure` and `account.read` with `at`, against a recording system that answers `incus file` as the Incus daemon and
//! its client do on the nested fleet: every call is kept; an entry inside the instance is a file, a folder or a link with its
//! owner and mode; `pull --archive` into a missing Node folder fails on the client's first local call for the entry's type;
//! and a folder's owner is set only when the uid is mapped.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    File { bytes: Vec<u8>, uid: u32, gid: u32, mode: u32 },
    Folder { uid: u32, gid: u32, mode: u32 },
    Link { target: String },
}

struct Incus {
    root: tempfile::TempDir,
    /// Every `incus` call, as it ran.
    calls: RefCell<Vec<Vec<String>>>,
    /// What the instance holds, by path.
    entries: RefCell<BTreeMap<String, Entry>>,
    /// The owner and mode `pull --archive` gave each copy on the Node; a test runs as no user that could set them.
    pulled: RefCell<BTreeMap<PathBuf, (u32, u32, u32)>>,
    /// Whether `create` leaves a folder `0:0`, as Incus does for an id outside the instance's map.
    unmapped: Cell<bool>,
    /// What `incus query /1.0/instances/copy-1/state?project=copies` reports as `status`.
    status: Cell<&'static str>,
    /// The `prlimit --fsize` bound of each call, `None` for a call without it.
    bounds: RefCell<Vec<Option<u64>>>,
    /// What goes wrong in the next pull, push, or rename, if anything.
    fault: RefCell<Option<Fault>>,
}

/// One failure a test sets up for `at` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fault {
    /// The probe, or the archive pull, fails with this message, as a refused or broken transport does.
    Probe(&'static str),
    Held(&'static str),
    /// The entry goes, or a folder takes its place, between the probe and the archive pull.
    Vanishes,
    BecomesFolder,
    /// The staged copy's owner, or its bytes, cannot be read on the Node.
    Owner,
    Bytes,
    /// `incus file push` writes truncated partial bytes to the destination and fails, as an interrupted or disk-full push does.
    PushPartial(&'static str),
    /// `incus file push` succeeds but leaves an unmapped owner (`0:0`), before verification.
    PushWrongOwner,
    /// The atomic rename inside the instance fails with this message.
    Rename(&'static str),
}

impl Incus {
    fn new() -> Self {
        let incus = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            calls: RefCell::default(),
            entries: RefCell::default(),
            pulled: RefCell::default(),
            unmapped: Cell::new(false),
            status: Cell::new("Running"),
            bounds: RefCell::default(),
            fault: RefCell::default(),
        };
        std::fs::create_dir_all(incus.path("/tmp")).expect("tmp");
        std::fs::create_dir_all(incus.path("/var/scratch")).expect("scratch");
        std::fs::write(incus.path("/var/scratch/base.bundle"), b"bundle").expect("bundle");
        incus.folder("/tmp", 0o1777);
        incus.folder("/tmp/scratch", 0o755);
        incus
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }

    /// Each call as its verb and the instance path it names: `probe`, `held`, `push`, `create`, `delete`, `delete --force`,
    /// `pull`, `query`, or `rename`.
    fn verbs(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|argv| {
                if argv.get(1).map(String::as_str) == Some("query") {
                    return format!("query {}", argv[2]);
                }
                if argv.get(3).map(String::as_str) == Some("exec") {
                    return format!("rename {}", argv.last().map(String::as_str).unwrap_or_default());
                }
                let verb = match (argv[4].as_str(), argv[5].as_str()) {
                    ("pull", "--archive") if argv[7].ends_with("/none/held") => "probe",
                    ("pull", "--archive") => "held",
                    ("delete", "--force") => "delete --force",
                    (verb, _) => verb,
                };
                let path = argv.iter().find_map(|part| part.strip_prefix("copy-1")).unwrap_or_default();
                format!("{verb} {path}")
            })
            .collect()
    }

    fn file(&self, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) {
        self.entries.borrow_mut().insert(path.to_owned(), Entry::File { bytes: bytes.to_vec(), uid, gid, mode });
    }

    fn folder(&self, path: &str, mode: u32) {
        self.entries.borrow_mut().insert(path.to_owned(), Entry::Folder { uid: 0, gid: 0, mode });
    }

    fn link(&self, path: &str, target: &str) {
        self.entries.borrow_mut().insert(path.to_owned(), Entry::Link { target: target.to_owned() });
    }

    fn entry(&self, path: &str) -> Option<Entry> {
        self.entries.borrow().get(path).cloned()
    }

    /// The entry after a final link, as a reader of the path meets it.
    fn followed(&self, path: &str) -> Option<Entry> {
        match self.entry(path) {
            Some(Entry::Link { target }) => self.entry(&target),
            other => other,
        }
    }

    fn reset(&self) {
        self.calls.borrow_mut().clear();
    }

    fn exec_in(&self, argv: &[String]) -> Exit {
        let done = Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() };
        let error = |message: String| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        if let Some(Fault::Rename(message)) = self.fault.borrow().clone() {
            return error(message.to_owned());
        }
        if argv.len() == 17 && argv[11..15] == ["/usr/bin/mv", "-T", "-f", "--"] {
            let (from, to) = (&argv[15], &argv[16]);
            if matches!(self.entry(to), Some(Entry::Folder { .. })) {
                return error(format!("mv: cannot overwrite directory '{to}'"));
            }
            let Some(entry) = self.entries.borrow_mut().remove(from) else {
                return error(format!("mv: cannot stat '{from}': No such file or directory"));
            };
            self.entries.borrow_mut().insert(to.clone(), entry);
            return done;
        }
        error(format!("unexpected exec {argv:?}"))
    }

    fn push_in(&self, path: String, content: &[u8], uid: u32, gid: u32, mode: u32) -> Exit {
        let done = Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() };
        let error = |message: String| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned()).unwrap_or_default();
        if !matches!(self.followed(&parent), Some(Entry::Folder { .. })) {
            return error(format!("Failed to open target file \"{path}\": file does not exist"));
        }
        match self.fault.borrow().clone() {
            Some(Fault::PushPartial(message)) => {
                let partial = &content[..content.len().min(4)];
                self.entries.borrow_mut().insert(path, Entry::File { bytes: partial.to_vec(), uid, gid, mode });
                error(message.to_owned())
            }
            Some(Fault::PushWrongOwner) => {
                self.entries.borrow_mut().insert(path, Entry::File { bytes: content.to_vec(), uid: 0, gid: 0, mode });
                done
            }
            _ => {
                self.entries.borrow_mut().insert(path, Entry::File { bytes: content.to_vec(), uid, gid, mode });
                done
            }
        }
    }
}

impl System for Incus {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        // `prlimit --fsize=<n>:<n> -- <incus argv>`: the kernel stops the client's writes at `n` bytes.
        let (bound, argv) = match argv.first().map(String::as_str) {
            Some("/usr/bin/prlimit") => {
                let limit = argv[1].strip_prefix("--fsize=").and_then(|limits| limits.split_once(':')).filter(|(soft, hard)| soft == hard).map(|(soft, _)| soft.parse::<u64>().expect("a bound"));
                if argv[2] != "--" {
                    return Err(format!("the bounded command does not follow --: {argv:?}"));
                }
                (Some(limit.expect("--fsize=<n>:<n>")), &argv[3..])
            }
            _ => (None, argv),
        };
        self.bounds.borrow_mut().push(bound);
        self.calls.borrow_mut().push(argv.to_vec());
        let inside = |target: &str| target.find('/').map_or_else(String::new, |slash| target[slash..].to_owned());
        let flag = |name: &str| argv.iter().position(|part| part == name).map(|at| argv[at + 1].clone()).expect("a flag");
        let done = |stdout: Vec<u8>| Exit { code: Some(0), stdout, stderr: Vec::new() };
        let error = |message: String| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        let missing = || error("file does not exist".to_owned());
        if argv.get(1).map(String::as_str) == Some("query") {
            return Ok(done(json!({"status": self.status.get()}).to_string().into_bytes()));
        }
        if argv.get(3).map(String::as_str) == Some("exec") {
            return Ok(self.exec_in(argv));
        }
        let last = argv.last().expect("a target");
        Ok(match (argv[4].as_str(), argv[5].as_str()) {
            ("push", _) => {
                let (uid, gid, mode) = (flag("--uid").parse().expect("uid"), flag("--gid").parse().expect("gid"), u32::from_str_radix(&flag("--mode"), 8).expect("mode"));
                self.push_in(inside(last), stdin.expect("content on standard input"), uid, gid, mode)
            }
            ("create", _) => {
                let (uid, gid) = if self.unmapped.get() { (0, 0) } else { (flag("--uid").parse().expect("uid"), flag("--gid").parse().expect("gid")) };
                self.entries.borrow_mut().insert(inside(last), Entry::Folder { uid, gid, mode: u32::from_str_radix(&flag("--mode"), 8).expect("mode") });
                done(Vec::new())
            }
            ("delete", _) => match self.entries.borrow_mut().remove(&inside(last)) {
                Some(_) => done(Vec::new()),
                None => missing(),
            },
            ("pull", "--archive") => {
                let copy = PathBuf::from(&argv[7]);
                let local = copy.display().to_string();
                let probe = !copy.parent().expect("a parent").exists();
                let fault = self.fault.borrow().clone();
                match (&fault, probe) {
                    (Some(Fault::Probe(message)), true) | (Some(Fault::Held(message)), false) => return Ok(error((*message).to_owned())),
                    (Some(Fault::Vanishes), false) => drop(self.entries.borrow_mut().remove(&inside(&argv[6]))),
                    (Some(Fault::BecomesFolder), false) => self.folder(&inside(&argv[6]), 0o755),
                    _ => {}
                }
                let entry = self.entry(&inside(&argv[6]));
                if probe {
                    return Ok(match entry {
                        None => missing(),
                        Some(Entry::Folder { .. }) => error(format!("mkdir {local}: no such file or directory")),
                        Some(Entry::Link { target }) => error(format!("symlink {target} {local}: no such file or directory")),
                        Some(Entry::File { .. }) => error(format!("open {local}: no such file or directory")),
                    });
                }
                match entry {
                    None => missing(),
                    Some(Entry::File { bytes, uid, gid, mode }) => {
                        // Under the bound, the write stops at it and the client fails, as Linux's `EFBIG` makes it.
                        let kept = bound.map_or(bytes.len(), |bound| bytes.len().min(usize::try_from(bound).expect("a small bound")));
                        std::fs::write(&copy, &bytes[..kept]).expect("the pulled copy");
                        if kept < bytes.len() {
                            return Ok(error(format!("write {local}: file too large")));
                        }
                        if fault == Some(Fault::Bytes) {
                            std::fs::set_permissions(&copy, std::os::unix::fs::PermissionsExt::from_mode(0o000)).expect("seal the copy");
                        }
                        if fault != Some(Fault::Owner) {
                            self.pulled.borrow_mut().insert(copy, (uid, gid, mode));
                        }
                        done(Vec::new())
                    }
                    Some(Entry::Folder { uid, gid, mode }) => {
                        std::fs::create_dir(&copy).expect("the pulled folder");
                        self.pulled.borrow_mut().insert(copy, (uid, gid, mode));
                        done(Vec::new())
                    }
                    Some(Entry::Link { target }) => {
                        std::os::unix::fs::symlink(target, &copy).expect("the pulled link");
                        done(Vec::new())
                    }
                }
            }
            ("pull", target) => match self.followed(&inside(target)) {
                Some(Entry::File { bytes, .. }) => done(bytes),
                Some(Entry::Folder { .. }) => error("--recursive/-r is required when pulling directories".to_owned()),
                _ => missing(),
            },
            _ => error("unexpected".to_owned()),
        })
    }

    fn owner_of(&self, path: &Path) -> Result<(u32, u32, u32), String> {
        self.pulled.borrow().get(path).copied().ok_or_else(|| format!("no copy {}", path.display()))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        if name == "u" { Ok(1000) } else { Err(format!("no user {name}")) }
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        if name == "g" { Ok(1000) } else { Err(format!("no group {name}")) }
    }
}

/// A change to the instance before an order runs.
type Setup = dyn Fn(&Incus);

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

fn bundle(uid: u32, gid: u32, mode: &str) -> Value {
    json!({
        "state": "file", "at": at(), "path": "/tmp/scratch/base.bundle",
        "content": {"node_file": "/var/scratch/base.bundle"}, "source_sha256": sha256(b"bundle"),
        "owner": {"uid": uid, "gid": gid, "mode": mode},
    })
}

fn folder(path: &str) -> Value {
    json!({"state": "directory", "at": at(), "path": path, "owner": {"uid": 0, "gid": 2750, "mode": "755"}})
}

fn code(result: Result<u32, Failure>) -> Result<u32, &'static str> {
    result.map_err(|failure| failure.code)
}

#[test]
fn a_node_file_is_pushed_from_standard_input_into_a_folder_and_read_back_with_its_owner() {
    let incus = Incus::new();
    assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(1));
    let calls = incus.calls();
    assert_eq!(
        incus.verbs(),
        ["probe /tmp/scratch/base.bundle", "probe /tmp/scratch", "push /tmp/scratch/base.bundle", "probe /tmp/scratch/base.bundle", "held /tmp/scratch/base.bundle"]
    );
    assert_eq!(calls[2], strings(&["/usr/bin/incus", "--project", "copies", "file", "push", "--uid", "0", "--gid", "2750", "--mode", "0640", "-", "copy-1/tmp/scratch/base.bundle"]));
    // A probe copies into a folder that does not exist under a private folder of its own; none is left behind.
    assert_eq!(calls[0][..7], strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "--archive", "copy-1/tmp/scratch/base.bundle"]));
    assert!(calls[0][7].starts_with(&incus.path("/tmp/incus-file-").display().to_string()));
    assert_eq!(std::fs::read_dir(incus.path("/tmp")).expect("tmp").count(), 0);
    assert_eq!(incus.entry("/tmp/scratch/base.bundle"), Some(Entry::File { bytes: b"bundle".to_vec(), uid: 0, gid: 2750, mode: 0o640 }));
}

#[test]
fn a_file_that_holds_the_content_owner_and_mode_answers_0_and_any_difference_writes_it_again() {
    let incus = Incus::new();
    incus.file("/tmp/scratch/base.bundle", b"bundle", 0, 2750, 0o640);
    assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(0));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/base.bundle", "held /tmp/scratch/base.bundle"]);
    for (bytes, uid, gid, mode) in [(&b"older"[..], 0, 2750, 0o640), (b"bundle", 1000, 2750, 0o640), (b"bundle", 0, 0, 0o640), (b"bundle", 0, 2750, 0o644)] {
        incus.file("/tmp/scratch/base.bundle", bytes, uid, gid, mode);
        incus.reset();
        assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(1), "{uid} {gid} {mode:o}");
        assert_eq!(incus.verbs(), ["probe /tmp/scratch/base.bundle", "held /tmp/scratch/base.bundle", "push /tmp/scratch/base.bundle", "probe /tmp/scratch/base.bundle", "held /tmp/scratch/base.bundle"]);
        assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(0));
    }
}

#[test]
fn a_file_is_never_written_through_a_link_into_a_folder_or_a_missing_parent() {
    let cases: [(&Setup, Vec<&str>); 5] = [
        (&|incus: &Incus| incus.link("/tmp/scratch/base.bundle", "/etc/shadow"), vec!["probe /tmp/scratch/base.bundle"]),
        (&|incus: &Incus| incus.link("/tmp/scratch/base.bundle", "/tmp/nothere"), vec!["probe /tmp/scratch/base.bundle"]),
        (&|incus: &Incus| incus.folder("/tmp/scratch/base.bundle", 0o755), vec!["probe /tmp/scratch/base.bundle"]),
        (&|incus: &Incus| drop(incus.entries.borrow_mut().remove("/tmp/scratch")), vec!["probe /tmp/scratch/base.bundle", "probe /tmp/scratch"]),
        (&|incus: &Incus| incus.link("/tmp/scratch", "/etc"), vec!["probe /tmp/scratch/base.bundle", "probe /tmp/scratch"]),
    ];
    for (setup, verbs) in cases {
        let incus = Incus::new();
        incus.file("/etc/shadow", b"secret", 0, 42, 0o640);
        setup(&incus);
        assert_eq!(code(file_ensure(&incus, &bundle(0, 2750, "0640"))), Err("file.ensure_failed"));
        assert_eq!(incus.verbs(), verbs);
        assert_eq!(incus.entry("/etc/shadow"), Some(Entry::File { bytes: b"secret".to_vec(), uid: 0, gid: 42, mode: 0o640 }));
    }
}

#[test]
fn a_missing_folder_is_made_in_its_parent_with_numeric_ids_and_read_back_and_a_present_one_answers_0() {
    let incus = Incus::new();
    assert_eq!(file_ensure(&incus, &folder("/tmp/scratch/sync")), Ok(1));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/sync", "probe /tmp/scratch", "create /tmp/scratch/sync", "probe /tmp/scratch/sync", "held /tmp/scratch/sync"]);
    assert_eq!(
        incus.calls()[2],
        strings(&["/usr/bin/incus", "--project", "copies", "file", "create", "--type", "directory", "--uid", "0", "--gid", "2750", "--mode", "0755", "copy-1/tmp/scratch/sync"])
    );
    // A folder that is there answers 0 without an owner or mode check: no `incus file` command reads them.
    incus.reset();
    assert_eq!(file_ensure(&incus, &folder("/tmp/scratch/sync")), Ok(0));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/sync"]);
}

#[test]
fn a_folder_is_not_made_through_a_link_in_a_missing_parent_or_with_an_owner_incus_did_not_set() {
    let incus = Incus::new();
    incus.link("/tmp/scratch/sync", "/etc");
    assert_eq!(code(file_ensure(&incus, &folder("/tmp/scratch/sync"))), Err("file.ensure_failed"));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/sync"]);

    incus.reset();
    assert_eq!(code(file_ensure(&incus, &folder("/tmp/missing/sync"))), Err("file.ensure_failed"));
    assert_eq!(incus.verbs(), ["probe /tmp/missing/sync", "probe /tmp/missing"]);
    assert_eq!(incus.entry("/tmp/missing"), None);

    incus.reset();
    incus.file("/tmp/scratch/file", b"", 0, 0, 0o644);
    assert_eq!(code(file_ensure(&incus, &folder("/tmp/scratch/file"))), Err("file.ensure_failed"));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/file"]);

    incus.reset();
    incus.unmapped.set(true);
    assert_eq!(code(file_ensure(&incus, &folder("/tmp/scratch/new"))), Err("file.ensure_failed"));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch/new", "probe /tmp/scratch", "create /tmp/scratch/new", "probe /tmp/scratch/new", "held /tmp/scratch/new"]);
}

#[test]
fn absent_removes_a_file_or_a_link_itself_and_a_folder_only_with_recursive() {
    let absent = |path: &str, recursive: bool| json!({"state": "absent", "at": at(), "path": path, "recursive": recursive});
    let incus = Incus::new();
    incus.file("/tmp/scratch/file", b"x", 0, 0, 0o644);
    incus.link("/tmp/scratch/link", "/tmp/scratch");
    incus.link("/tmp/scratch/dangling", "/tmp/nothere");
    for path in ["/tmp/scratch/file", "/tmp/scratch/link", "/tmp/scratch/dangling"] {
        incus.reset();
        assert_eq!(file_ensure(&incus, &absent(path, false)), Ok(1), "{path}");
        assert_eq!(incus.calls()[1], strings(&["/usr/bin/incus", "--project", "copies", "file", "delete", &format!("copy-1{path}")]));
        assert_eq!(incus.verbs(), [format!("probe {path}"), format!("delete {path}"), format!("probe {path}")]);
        assert_eq!(file_ensure(&incus, &absent(path, false)), Ok(0));
    }
    // The link's target, a folder, is still there: only the entry itself went.
    assert!(matches!(incus.entry("/tmp/scratch"), Some(Entry::Folder { .. })));

    incus.reset();
    assert_eq!(code(file_ensure(&incus, &absent("/tmp/scratch", false))), Err("file.input_invalid"));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch"]);
    incus.reset();
    assert_eq!(file_ensure(&incus, &absent("/tmp/scratch", true)), Ok(1));
    assert_eq!(incus.calls()[1], strings(&["/usr/bin/incus", "--project", "copies", "file", "delete", "--force", "copy-1/tmp/scratch"]));
    assert_eq!(file_ensure(&incus, &json!({"state": "absent", "at": at(), "path": "/tmp/scratch"})), Ok(0));
}

#[test]
fn a_node_file_that_no_longer_hashes_to_its_digest_is_not_pushed() {
    let incus = Incus::new();
    let mut input = bundle(0, 2750, "0640");
    input["source_sha256"] = json!(sha256(b"other"));
    assert_eq!(code(file_ensure(&incus, &input)), Err("file.source_mismatch"));
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn orders_outside_the_shape_are_refused_before_any_call() {
    let incus = Incus::new();
    let owner = json!({"uid": 0, "gid": 0, "mode": "0640"});
    let instance = |project: &str, name: &str| json!({"instance": {"project": project, "name": name}});
    let refused = [
        // A Node file is a content source only for a path inside an instance.
        json!({"state": "file", "path": "/tmp/base.bundle", "content": {"node_file": "/var/scratch/base.bundle"}, "owner": {"user": "root", "group": "root", "mode": "0640"}}),
        // Only an omitted `at` selects the Node, and every struct is an object, never a positional array.
        json!({"state": "directory", "at": null, "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": [{"project": "copies", "name": "copy-1"}], "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": {"instance": ["copies", "copy-1"]}, "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": at(), "path": "/tmp/scratch", "owner": [0, 0, "0755"]}),
        json!({"state": "file", "at": at(), "path": "/tmp/base.bundle", "content": ["/var/scratch/base.bundle"], "owner": owner}),
        json!({"state": "file", "at": at(), "path": "/tmp/base.bundle", "content": {"blob": ["0"]}, "owner": owner}),
        json!({"state": "directory", "at": instance("copies", "copy_1"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": instance("copies", "copy-1-"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": instance("copies", "123"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": instance("my_copies", "copy-1"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": instance("copies.", "copy-1"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": instance(&"p".repeat(65), "copy-1"), "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": {"instance": {"project": "copies", "name": "copy-1", "user": "root"}}, "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": at(), "path": "/tmp/../etc", "owner": owner}),
        json!({"state": "directory", "at": at(), "path": "/tmp/scratch", "owner": {"uid": 0, "gid": 0, "mode": "10000"}}),
        json!({"state": "directory", "at": at(), "path": "/tmp/scratch", "owner": {"user": "root", "group": "root", "mode": "0755"}}),
        json!({"state": "file", "at": at(), "path": "/tmp/base.bundle", "content": {"node_file": "var/scratch/base.bundle"}, "owner": owner}),
        json!({"state": "file", "at": at(), "path": "/tmp/base.bundle", "content": {"node_file": "/var/scratch/base.bundle", "blob": {"sha256": "0"}}, "owner": owner}),
        json!({"state": "file", "at": at(), "path": "/tmp/base.bundle", "content": {"node_file": "/var/scratch/base.bundle"}, "owner": owner, "from_sha256": sha256(b"bundle")}),
        json!({"state": "link", "at": at(), "path": "/tmp/link", "target": "/tmp", "user": "root", "group": "root"}),
    ];
    for input in refused {
        assert_eq!(code(file_ensure(&incus, &input)), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn instance_and_project_names_follow_the_incus_rules() {
    let incus = Incus::new();
    let read = |project: &str, name: &str| account_read(&incus, &json!({"user": "agent", "at": {"instance": {"project": project, "name": name}}})).map_err(|failure| failure.code);
    // The rule Incus 7.0.2 applies: `:`, control characters and DEL are admitted in a project name.
    for (project, name) in [
        ("copies", "1ab"),
        ("copies", &"a".repeat(63)),
        ("copies", &"9".repeat(21)),
        (&"p".repeat(64), "copy-1"),
        ("a.b", "a--b"),
        ("a@b~c", "A1"),
        ("1", "x"),
        ("a:b", "x"),
        ("a\u{1}b", "x"),
        ("a\u{7f}b", "x"),
        ("aéb", "x"),
    ] {
        assert_eq!(read(project, name), Err("account.read_failed"), "{project} {name}");
    }
    let calls = incus.calls().len();
    for (project, name) in [
        ("copies", "123"),
        ("copies", "-ab"),
        ("copies", "ab-"),
        ("copies", "a.b"),
        ("copies", "a_b"),
        ("copies", "aéb"),
        ("copies", &"a".repeat(64)),
        ("copies", ""),
        ("a_b", "x"),
        ("ab.", "x"),
        ("-ab", "x"),
        ("a b", "x"),
        ("a+b", "x"),
        ("a/b", "x"),
        ("a\tb", "x"),
        ("a\u{a0}b", "x"),
        ("a\u{2003}b", "x"),
        ("a$b", "x"),
        ("a?b", "x"),
        ("a&b", "x"),
        ("a\"b", "x"),
        ("a'b", "x"),
        ("a`b", "x"),
        ("a*b", "x"),
        ("éa", "x"),
        (&"p".repeat(65), "x"),
        ("", "x"),
        // No argument can carry a NUL: refused apart from the naming rule.
        ("a\0b", "x"),
    ] {
        assert_eq!(read(project, name), Err("host.input_invalid"), "{project} {name}");
    }
    assert_eq!(incus.calls().len(), calls);
}

#[test]
fn account_read_inside_an_instance_parses_its_own_files_through_incus_file_pull() {
    let incus = Incus::new();
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\nagent:x:1000:2750:Agent:/home/agent:/bin/bash\n", 0, 0, 0o644);
    incus.file("/etc/group", b"root:x:0:\nagent:x:002750:\n", 0, 0, 0o644);
    let read = |input: Value| account_read(&incus, &input).map(|answer| serde_json::to_value(answer).expect("json")).map_err(|failure| failure.code);
    // The group's gid is matched as a number, as NSS reads it.
    assert_eq!(read(json!({"user": "agent", "at": at()})), Ok(json!({"state": "present", "user": "agent", "uid": 1000, "gid": 2750, "group": "agent", "home": "/home/agent"})));
    assert_eq!(
        incus.calls(),
        [
            strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/etc/passwd", "-"]),
            strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/etc/group", "-"]),
        ]
    );
    assert_eq!(read(json!({"user": "ghost", "at": at()})), Ok(json!({"state": "absent"})));
    // Only an omitted `at` reads the Node: `null` and positional arrays are refused before any lookup.
    incus.reset();
    for input in [json!({"user": "agent", "at": null}), json!({"user": "agent", "at": [at()]}), json!({"user": "agent", "at": {"instance": ["copies", "copy-1"]}}), json!(["agent"])] {
        assert_eq!(read(input.clone()), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
    // A primary group the instance does not hold, or no account file, is no answer.
    incus.file("/etc/group", b"root:x:0:\n", 0, 0, 0o644);
    assert_eq!(read(json!({"user": "agent", "at": at()})), Err("account.read_failed"));
    incus.entries.borrow_mut().remove("/etc/passwd");
    assert_eq!(read(json!({"user": "agent", "at": at()})), Err("account.read_failed"));
}

/// `file.read` of `path` inside the instance, as its wire JSON.
fn read_in(incus: &Incus, input: &Value) -> Result<Value, &'static str> {
    file_read(incus, input).map(|answer| serde_json::to_value(answer).expect("json")).map_err(|failure| failure.code)
}

#[test]
fn file_read_at_answers_a_plain_files_digest_owner_and_mode_from_one_archive_copy() {
    let incus = Incus::new();
    incus.file("/etc/systemd/system/tunnel.service", b"# Managed\n[Unit]\n", 0, 0, 0o4644);
    let answer = read_in(&incus, &json!({"path": "/etc/systemd/system/tunnel.service", "at": at()}));
    assert_eq!(answer, Ok(json!({"state": "present", "type": "file", "sha256": sha256(b"# Managed\n[Unit]\n"), "uid": 0, "gid": 0, "mode": "4644"})));
    assert_eq!(incus.verbs(), ["probe /etc/systemd/system/tunnel.service", "held /etc/systemd/system/tunnel.service"]);
    // A range comes from the same copy as the digest, with the file's size.
    incus.reset();
    let answer = read_in(&incus, &json!({"path": "/etc/systemd/system/tunnel.service", "at": at(), "content": {"offset": 2, "length": 7}}));
    assert_eq!(
        answer,
        Ok(json!({"state": "present", "type": "file", "sha256": sha256(b"# Managed\n[Unit]\n"), "uid": 0, "gid": 0, "mode": "4644", "content": {"offset": 2, "length": 7, "base64": "TWFuYWdlZA=="}, "size": 17}))
    );
    assert_eq!(incus.verbs().len(), 2);
    // The pulled copies are gone from the Node.
    assert_eq!(std::fs::read_dir(incus.path("/tmp")).expect("tmp").count(), 0);
}

#[test]
fn file_read_at_answers_absent_a_folder_and_a_link_itself_and_never_follows_a_link() {
    let incus = Incus::new();
    assert_eq!(read_in(&incus, &json!({"path": "/etc/gone.service", "at": at()})), Ok(json!({"state": "absent"})));
    assert_eq!(incus.verbs(), ["probe /etc/gone.service"]);
    // The link at the unit path answers `symlink`, also when its target is a plain file: main's grep follows it (accepted).
    incus.file("/opt/unit.service", b"# Managed\n", 0, 0, 0o644);
    incus.link("/etc/systemd/system/tunnel.service", "/opt/unit.service");
    incus.reset();
    assert_eq!(read_in(&incus, &json!({"path": "/etc/systemd/system/tunnel.service", "at": at()})), Ok(json!({"state": "present", "type": "symlink"})));
    assert_eq!(incus.verbs(), ["probe /etc/systemd/system/tunnel.service"], "nothing past the link is read");
    incus.reset();
    assert_eq!(read_in(&incus, &json!({"path": "/tmp/scratch", "at": at()})), Ok(json!({"state": "present", "type": "directory"})));
    assert_eq!(incus.verbs(), ["probe /tmp/scratch"]);
    // `content` of a folder or a link fails, and never answers absent.
    for path in ["/tmp/scratch", "/etc/systemd/system/tunnel.service"] {
        assert_eq!(read_in(&incus, &json!({"path": path, "at": at(), "content": {"offset": 0, "length": 1}})), Err("file.read_failed"), "{path}");
    }
}

#[test]
fn file_read_at_refuses_orders_outside_the_shape_before_any_call_and_without_it_runs_no_incus() {
    let incus = Incus::new();
    let instance = |project: &str, name: &str| json!({"instance": {"project": project, "name": name}});
    for input in [
        json!({"path": "/etc/hostname", "at": null}),
        json!({"path": "/etc/hostname", "at": [instance("copies", "copy-1")]}),
        json!({"path": "/etc/hostname", "at": {"instance": ["copies", "copy-1"]}}),
        json!({"path": "/etc/hostname", "at": {"instance": {"project": "copies", "name": "copy-1", "user": "root"}}}),
        json!({"path": "/etc/hostname", "at": instance("copies", "copy_1")}),
        json!({"path": "/etc/hostname", "at": instance("my_copies", "copy-1")}),
        json!({"path": "etc/hostname", "at": at()}),
        json!({"path": "/etc/../hostname", "at": at()}),
        json!({"path": "/etc/hostname", "at": at(), "content": {"offset": 0, "length": 0}}),
        json!({"path": "/etc/hostname", "at": at(), "content": null}),
        json!({"path": "/etc/hostname", "at": at(), "follow": true}),
    ] {
        assert_eq!(read_in(&incus, &input), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
    // Without `at`, the Node's path is read as before: no `incus` call, and the answer of the Node's own read.
    std::fs::write(incus.path("/tmp/node.conf"), b"node\n").expect("a node file");
    let answer = read_in(&incus, &json!({"path": "/tmp/node.conf"})).expect("the Node's read");
    assert_eq!((answer["state"].clone(), answer["type"].clone(), answer["sha256"].clone()), (json!("present"), json!("file"), json!(sha256(b"node\n"))));
    let mut keys: Vec<&str> = answer.as_object().expect("an object").keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["gid", "mode", "sha256", "state", "type", "uid"]);
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

/// The bound of every pull of `file.read` with `at`: 1 MiB, and one byte more that marks a larger entry.
const STAGED: u64 = 1024 * 1024 + 1;

/// Whether the Node's scratch folder holds anything a read left behind.
fn staging_left(incus: &Incus) -> usize {
    std::fs::read_dir(incus.path("/tmp")).expect("tmp").count()
}

#[test]
fn file_read_at_bounds_every_pull_and_refuses_an_entry_that_reaches_the_bound_leaving_no_staging() {
    let incus = Incus::new();
    // 1 MiB is within the bound, and every pull of the read, the probe included, runs under it.
    let mib = vec![b'x'; 1024 * 1024];
    incus.file("/etc/unit.service", &mib, 0, 0, 0o644);
    let answer = read_in(&incus, &json!({"path": "/etc/unit.service", "at": at()})).expect("1 MiB reads");
    assert_eq!(answer["sha256"], json!(sha256(&mib)));
    assert_eq!(*incus.bounds.borrow(), [Some(STAGED), Some(STAGED)]);
    // One byte more, or a device that never ends, stops at the bound and fails, whether content is asked or not.
    let more = vec![b'x'; 1024 * 1024 + 1];
    let endless = vec![0; 4 * 1024 * 1024];
    for (bytes, content) in [(&more, None), (&endless, None), (&endless, Some(json!({"offset": 0, "length": 16})))] {
        incus.file("/dev/zero", bytes, 0, 0, 0o666);
        let mut input = json!({"path": "/dev/zero", "at": at()});
        if let Some(content) = content {
            input["content"] = content;
        }
        assert_eq!(read_in(&incus, &input), Err("file.read_failed"), "{input}");
        assert_eq!(staging_left(&incus), 0, "no partial staging stays");
    }
    // `file.ensure` keeps its unbounded pulls.
    incus.bounds.borrow_mut().clear();
    assert_eq!(code(file_ensure(&incus, &json!({"state": "absent", "at": at(), "path": "/etc/unit.service"}))), Ok(1));
    assert!(incus.bounds.borrow().iter().all(Option::is_none));
}

#[test]
fn file_read_at_answers_absent_only_for_a_path_that_is_gone_and_fails_every_other_failure() {
    let read = |fault: Fault| {
        let incus = Incus::new();
        incus.file("/etc/unit.service", b"# Managed\n", 0, 0, 0o644);
        *incus.fault.borrow_mut() = Some(fault);
        let answer = read_in(&incus, &json!({"path": "/etc/unit.service", "at": at()}));
        assert_eq!(staging_left(&incus), 0, "no staging stays");
        (answer, incus.verbs())
    };
    // A refused or broken transport at the probe, or at the archive pull, is no answer.
    for message in ["Forbidden", "Failed to connect to the daemon: permission denied", "Instance is not running"] {
        assert_eq!(read(Fault::Probe(message)).0, Err("file.read_failed"), "{message}");
        assert_eq!(read(Fault::Held(message)), (Err("file.read_failed"), vec!["probe /etc/unit.service".to_owned(), "held /etc/unit.service".to_owned()]), "{message}");
    }
    // Gone between the two calls is absent; a folder in its place is not a plain file.
    assert_eq!(read(Fault::Vanishes).0, Ok(json!({"state": "absent"})));
    assert_eq!(read(Fault::BecomesFolder).0, Err("file.read_failed"));
    // A staged copy whose owner or bytes cannot be read on the Node fails. Root reads a sealed copy, so only the owner case
    // holds there.
    assert_eq!(read(Fault::Owner).0, Err("file.read_failed"));
    if std::fs::metadata("/proc/self").map(|meta| std::os::unix::fs::MetadataExt::uid(&meta)).expect("own uid") != 0 {
        assert_eq!(read(Fault::Bytes).0, Err("file.read_failed"));
    }
}

fn env_file(incus: &Incus, bytes: &str, uid: u32) {
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\nu:x:1000:1000:User:/home/u:/bin/bash\n", 0, 0, 0o644);
    incus.folder("/app", 0o755);
    incus.file("/app/.env", bytes.as_bytes(), uid, 1000, 0o640);
}

fn env_order(value: &str) -> Value {
    json!({"path": "/app/.env", "user": "u", "at": at(), "values": [{"key": "APP_URL", "value": value}, {"key": "NEW", "value": "y"}]})
}

fn staged_siblings(incus: &Incus) -> Vec<String> {
    incus.entries.borrow().keys().filter(|path| path.starts_with("/app/..env.partial-")).cloned().collect()
}

#[test]
fn dotenv_ensure_at_writes_literal_references_keeps_other_keys_and_repeats() {
    let incus = Incus::new();
    env_file(&incus, "# keep\nOTHER=stay\nAPP_URL=old\nAPP_URL=older\n", 1000);
    let order = env_order("https://$HOST/${NAME}");
    assert_eq!(dotenv_ensure(&incus, &order), Ok(1));
    let verbs = incus.verbs();
    assert!(verbs.iter().all(|verb| verb != "push /app/.env"), "never truncates live file in place: {verbs:?}");
    let pushed: Vec<&str> = verbs.iter().filter_map(|verb| verb.strip_prefix("push ")).collect();
    assert_eq!(pushed.len(), 1);
    let staged = pushed[0];
    assert!(staged.starts_with("/app/..env.partial-"), "staged beside target: {staged}");
    assert_eq!(
        verbs,
        [
            "probe /app/.env",
            "held /app/.env",
            "pull /etc/passwd",
            "query /1.0/instances/copy-1/state?project=copies",
            &format!("probe {staged}"),
            &format!("push {staged}"),
            &format!("probe {staged}"),
            &format!("held {staged}"),
            "rename /app/.env",
            "probe /app/.env",
            "held /app/.env",
        ]
    );
    assert_eq!(staged_siblings(&incus), Vec::<String>::new(), "no staged sibling left behind");
    let Entry::File { bytes, uid, gid, mode } = incus.entry("/app/.env").expect("file") else { panic!("a file") };
    assert_eq!(bytes, b"# keep\nOTHER=stay\nAPP_URL=old\nAPP_URL=https://$HOST/${NAME}\nNEW=y\n");
    assert_eq!((uid, gid, mode), (1000, 1000, 0o640));
    incus.reset();
    assert_eq!(dotenv_ensure(&incus, &order), Ok(0));
    assert_eq!(incus.verbs(), ["probe /app/.env", "held /app/.env", "pull /etc/passwd"]);
}

#[test]
fn dotenv_ensure_at_resolves_user_inside_the_instance_not_on_the_host() {
    // Guest-only user absent from the host (`system.user("guestapp")` fails) succeeds when the instance's `/etc/passwd` owns the file.
    let incus = Incus::new();
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\nguestapp:x:2001:2001:App:/home/guestapp:/bin/bash\n", 0, 0, 0o644);
    incus.folder("/app", 0o755);
    incus.file("/app/.env", b"OTHER=keep\nAPP_URL=old\n", 2001, 2001, 0o640);
    let guest_order = json!({"path": "/app/.env", "user": "guestapp", "at": at(), "values": [{"key": "APP_URL", "value": "https://guest.test"}]});
    assert_eq!(dotenv_ensure(&incus, &guest_order), Ok(1));
    assert_eq!(incus.entry("/app/.env"), Some(Entry::File { bytes: b"OTHER=keep\nAPP_URL=https://guest.test\n".to_vec(), uid: 2001, gid: 2001, mode: 0o640 }));

    // Differing host and guest UIDs for the same user name `"u"` (host 1000, guest 2500): guest UID 2500 is accepted and host UID 1000 is rejected.
    let incus = Incus::new();
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\nu:x:2500:2500:Guest U:/home/u:/bin/bash\n", 0, 0, 0o644);
    incus.folder("/app", 0o755);
    incus.file("/app/.env", b"APP_URL=old\n", 1000, 1000, 0o640);
    assert_eq!(dotenv_ensure(&incus, &env_order("https://new.test")).expect_err("host uid rejected").code, "dotenv.ensure_failed");
    assert!(incus.verbs().iter().all(|verb| !verb.starts_with("push")), "no write on uid mismatch");
    assert_eq!(incus.entry("/app/.env"), Some(Entry::File { bytes: b"APP_URL=old\n".to_vec(), uid: 1000, gid: 1000, mode: 0o640 }));

    incus.reset();
    incus.file("/app/.env", b"APP_URL=old\n", 2500, 2500, 0o640);
    assert_eq!(dotenv_ensure(&incus, &env_order("https://new.test")), Ok(1));
    assert_eq!(incus.entry("/app/.env"), Some(Entry::File { bytes: b"APP_URL=https://new.test\nNEW=y\n".to_vec(), uid: 2500, gid: 2500, mode: 0o640 }));

    // A user present on the host (`"u"`) but absent from the instance's `/etc/passwd` fails before any write.
    let incus = Incus::new();
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\n", 0, 0, 0o644);
    incus.folder("/app", 0o755);
    incus.file("/app/.env", b"APP_URL=old\n", 1000, 1000, 0o640);
    assert_eq!(dotenv_ensure(&incus, &env_order("https://new.test")).expect_err("absent guest user").code, "dotenv.ensure_failed");
    assert!(incus.verbs().iter().all(|verb| !verb.starts_with("push")), "no write for absent guest user");
}

#[test]
fn dotenv_ensure_at_preserves_live_file_and_metadata_when_push_verify_or_rename_fails() {
    let original = Entry::File { bytes: b"SECRET=keep-me\nAPP_URL=old\n".to_vec(), uid: 1000, gid: 1000, mode: 0o640 };

    // Interrupted / disk-full push leaves the live `.env` untouched, cleans up the partial staged file, and lets a retry succeed with all unrelated keys intact.
    let incus = Incus::new();
    env_file(&incus, "SECRET=keep-me\nAPP_URL=old\n", 1000);
    *incus.fault.borrow_mut() = Some(Fault::PushPartial("write: no space left on device"));
    assert_eq!(dotenv_ensure(&incus, &env_order("https://next.test")).expect_err("partial push").code, "dotenv.ensure_failed");
    assert_eq!(incus.entry("/app/.env"), Some(original.clone()), "live file bytes and metadata survive partial push");
    assert_eq!(staged_siblings(&incus), Vec::<String>::new(), "partial staged file removed");
    assert!(incus.verbs().iter().any(|verb| verb.starts_with("delete /app/..env.partial-")), "cleanup deleted staged file");

    // Retry after space returns succeeds and keeps the unrelated `SECRET` key.
    *incus.fault.borrow_mut() = None;
    assert_eq!(dotenv_ensure(&incus, &env_order("https://next.test")), Ok(1));
    assert_eq!(incus.entry("/app/.env"), Some(Entry::File { bytes: b"SECRET=keep-me\nAPP_URL=https://next.test\nNEW=y\n".to_vec(), uid: 1000, gid: 1000, mode: 0o640 }));

    // Staged metadata mismatch fails before rename, removes the staged copy, and leaves the live `.env` untouched.
    let incus = Incus::new();
    env_file(&incus, "SECRET=keep-me\nAPP_URL=old\n", 1000);
    *incus.fault.borrow_mut() = Some(Fault::PushWrongOwner);
    assert_eq!(dotenv_ensure(&incus, &env_order("https://next.test")).expect_err("owner mismatch").code, "dotenv.ensure_failed");
    assert!(incus.verbs().iter().all(|verb| !verb.starts_with("rename")), "no rename after metadata mismatch");
    assert_eq!(incus.entry("/app/.env"), Some(original.clone()));
    assert_eq!(staged_siblings(&incus), Vec::<String>::new());

    // Rename failure removes the staged copy and leaves the live `.env` untouched.
    let incus = Incus::new();
    env_file(&incus, "SECRET=keep-me\nAPP_URL=old\n", 1000);
    *incus.fault.borrow_mut() = Some(Fault::Rename("mv: failed"));
    assert_eq!(dotenv_ensure(&incus, &env_order("https://next.test")).expect_err("rename failed").code, "dotenv.ensure_failed");
    assert_eq!(incus.entry("/app/.env"), Some(original.clone()));
    assert_eq!(staged_siblings(&incus), Vec::<String>::new());

    // Stopped instance fails before staging any file.
    let incus = Incus::new();
    env_file(&incus, "SECRET=keep-me\nAPP_URL=old\n", 1000);
    incus.status.set("Stopped");
    assert_eq!(dotenv_ensure(&incus, &env_order("https://next.test")).expect_err("stopped instance").code, "dotenv.ensure_failed");
    assert!(incus.verbs().iter().all(|verb| !verb.starts_with("push")), "stopped instance stages nothing");
    assert_eq!(incus.entry("/app/.env"), Some(original));
}

#[test]
fn dotenv_ensure_at_fails_a_wrong_target_before_a_write() {
    let wrong = |setup: &Setup| {
        let incus = Incus::new();
        env_file(&incus, "APP_URL=old\n", 1000);
        setup(&incus);
        let before = incus.entry("/app/.env");
        let result = dotenv_ensure(&incus, &env_order("next"));
        assert!(incus.verbs().iter().all(|verb| !verb.starts_with("push")), "no write: {}", incus.verbs().join(", "));
        assert_eq!(incus.entry("/app/.env"), before);
        result.expect_err("refused").code
    };
    assert_eq!(wrong(&|incus| incus.link("/app/.env", "/etc/shadow")), "dotenv.ensure_failed");
    assert_eq!(wrong(&|incus| incus.folder("/app/.env", 0o755)), "dotenv.ensure_failed");
    assert_eq!(wrong(&|incus| drop(incus.entries.borrow_mut().remove("/app/.env"))), "dotenv.ensure_failed");
    assert_eq!(wrong(&|incus| incus.file("/app/.env", b"APP_URL=old\n", 0, 0, 0o640)), "dotenv.ensure_failed");
    assert_eq!(wrong(&|incus| drop(incus.entries.borrow_mut().remove("/etc/passwd"))), "dotenv.ensure_failed");
    let incus = Incus::new();
    env_file(&incus, "APP_URL=old\n", 1000);
    for input in [json!({"path": "/app/.env", "user": "u", "at": null, "values": [{"key": "A", "value": "1"}]}), json!({"path": "/app/.env", "user": "u", "at": ["copies"], "values": [{"key": "A", "value": "1"}]}), json!({"path": "/app/.env", "user": "u", "at": {"instance": {"project": "copies", "name": "-nope"}}, "values": [{"key": "A", "value": "1"}]})] {
        assert_eq!(dotenv_ensure(&incus, &input).expect_err("shape").code, "host.input_invalid");
    }
    assert!(incus.calls().is_empty(), "a refused at runs nothing");
    assert_eq!(incus.entry("/app/.env"), Some(Entry::File { bytes: b"APP_URL=old\n".to_vec(), uid: 1000, gid: 1000, mode: 0o640 }));
}

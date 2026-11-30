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
    /// The `prlimit --fsize` bound of each call, `None` for a call without it.
    bounds: RefCell<Vec<Option<u64>>>,
    /// What goes wrong in the next pull, if anything.
    fault: RefCell<Option<Fault>>,
    /// What `incus query` answers as the instance's `type`, and whether its init shares the executor's namespaces.
    kind: RefCell<&'static str>,
    shared: RefCell<Option<&'static str>>,
    /// Whether a made link reads back another target, the rename fails, or setting the kernel name fails or does not hold.
    link_fault: RefCell<bool>,
    rename_fails: RefCell<bool>,
    uts_fault: RefCell<Option<&'static str>>,
    /// Every rename under the init's root, as `pid folder from to`.
    renames: RefCell<Vec<String>>,
    /// The instance's status and its init's pid, as `incus query` answers its state, one pid per query; the last stays.
    status: RefCell<&'static str>,
    pids: RefCell<Vec<u32>>,
    /// The kernel's host name in the instance's UTS namespace, and every pid a thread joined that namespace of.
    uts: RefCell<String>,
    joined: RefCell<Vec<u32>>,
}

/// One failure a test sets up for `file.read` with `at`.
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
}

impl Incus {
    fn new() -> Self {
        let incus = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            calls: RefCell::default(),
            entries: RefCell::default(),
            pulled: RefCell::default(),
            unmapped: Cell::new(false),
            bounds: RefCell::default(),
            fault: RefCell::default(),
            status: RefCell::new("Running"),
            pids: RefCell::new(vec![4242]),
            uts: RefCell::new("copy-1".to_owned()),
            joined: RefCell::default(),
            kind: RefCell::new("container"),
            shared: RefCell::default(),
            link_fault: RefCell::default(),
            rename_fails: RefCell::default(),
            uts_fault: RefCell::default(),
            renames: RefCell::default(),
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

    /// Each call as its verb and the instance path it names: `probe`, `held`, `push`, `create`, `delete`, `delete --force`
    /// or `pull`.
    fn verbs(&self) -> Vec<String> {
        self.calls()
            .iter()
            .map(|argv| {
                if argv[1] == "query" {
                    return "query".to_owned();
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
        self.bounds.borrow_mut().clear();
    }

    /// `incus file pull <instance><path> <local>` without `--archive`: a plain file's bytes into `local`, stopped at `bound`; a
    /// folder is refused, as the client refuses it without `--recursive`.
    fn pull_to(&self, path: &str, local: &str, bound: Option<u64>) -> Exit {
        let error = |message: String| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        match self.followed(path) {
            Some(Entry::File { bytes, .. }) => {
                if let Some(Fault::Probe(message) | Fault::Held(message)) = self.fault.borrow().clone() {
                    return error(message.to_owned());
                }
                let kept = bound.map_or(bytes.len(), |bound| bytes.len().min(usize::try_from(bound).expect("a small bound")));
                std::fs::write(local, &bytes[..kept]).expect("the pulled copy");
                if kept < bytes.len() {
                    return error(format!("write {local}: file too large"));
                }
                Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() }
            }
            Some(Entry::Folder { .. }) => error("--recursive/-r is required when pulling directories".to_owned()),
            _ => error("file does not exist".to_owned()),
        }
    }

    /// Each `incus file` call with its `prlimit` bound.
    fn bounded(&self) -> Vec<(Option<u64>, Vec<String>)> {
        self.bounds.borrow().iter().copied().zip(self.calls().into_iter().filter(|argv| argv[1] != "query")).collect()
    }

    /// `incus file create --type=symlink --force <instance><path> <target>`: a link in a folder parent, never over a file or a
    /// folder.
    fn create_link(&self, argv: &[String]) -> Exit {
        let done = Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() };
        let error = |message: &str| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        if argv[6] != "--force" || argv[7] != "--" || argv.len() != 10 {
            return error("a link replaces one that is there only with --force, its operands after --");
        }
        let path = argv[8].find('/').map_or_else(String::new, |slash| argv[8][slash..].to_owned());
        let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned()).unwrap_or_default();
        if !matches!(self.followed(&parent), Some(Entry::Folder { .. })) {
            return error("file does not exist");
        }
        if matches!(self.entry(&path), Some(Entry::Folder { .. } | Entry::File { .. })) {
            return error("an entry that is not a link is there");
        }
        // The client cleans the target as Go's `path.Clean` would, as the fleet showed for `./new.txt`.
        let target = argv[9].strip_prefix("./").unwrap_or(&argv[9]).to_owned();
        if *self.link_fault.borrow() {
            self.link(&path, "elsewhere");
        } else {
            self.link(&path, &target);
        }
        done
    }

}

impl System for Incus {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        if argv == ["/usr/bin/incus", "query", "/1.0/instances/copy-1?project=copies"] {
            self.calls.borrow_mut().push(argv.to_vec());
            return Ok(json!({"type": *self.kind.borrow(), "status": *self.status.borrow()}).to_string());
        }
        if argv != ["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"] {
            return Err(format!("unexpected {argv:?}"));
        }
        self.calls.borrow_mut().push(argv.to_vec());
        let mut pids = self.pids.borrow_mut();
        let pid = if pids.len() > 1 { pids.remove(0) } else { pids[0] };
        Ok(json!({"status": *self.status.borrow(), "pid": pid}).to_string())
    }

    fn uts_hostname(&self, pid: u32, name: Option<&str>) -> Result<String, String> {
        self.joined.borrow_mut().push(pid);
        if let Some(name) = name {
            match *self.uts_fault.borrow() {
                Some("fails") => return Err("sethostname: Operation not permitted".to_owned()),
                Some("lost") => {}
                _ => *self.uts.borrow_mut() = name.to_owned(),
            }
        }
        Ok(self.uts.borrow().clone())
    }

    fn namespace(&self, pid: Option<u32>, kind: &str) -> Result<u64, String> {
        Ok(match pid {
            Some(_) if *self.shared.borrow() == Some(kind) => 1,
            Some(pid) => 1000 + u64::from(pid),
            None => 1,
        })
    }

    fn rename_in_root(&self, pid: u32, folder: &str, from: &str, to: &str) -> Result<(), String> {
        self.renames.borrow_mut().push(format!("{pid} {folder} {from} {to}"));
        if *self.rename_fails.borrow() {
            return Err("rename: Permission denied".to_owned());
        }
        let entry = self.entries.borrow_mut().remove(&format!("{folder}/{from}")).ok_or("rename: No such file or directory")?;
        self.entries.borrow_mut().insert(format!("{folder}/{to}"), entry);
        Ok(())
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
        let last = argv.last().expect("a target");
        Ok(match (argv[4].as_str(), argv[5].as_str()) {
            ("push", _) => {
                let path = inside(last);
                let parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned()).unwrap_or_default();
                if !matches!(self.followed(&parent), Some(Entry::Folder { .. })) {
                    return Ok(error(format!("Failed to open target file \"{path}\": file does not exist")));
                }
                let (uid, gid, mode) = (flag("--uid").parse().expect("uid"), flag("--gid").parse().expect("gid"), u32::from_str_radix(&flag("--mode"), 8).expect("mode"));
                self.entries.borrow_mut().insert(path, Entry::File { bytes: stdin.expect("content on standard input").to_vec(), uid, gid, mode });
                done(Vec::new())
            }
            ("create", "--type=symlink") => self.create_link(argv),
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
            ("pull", target) if argv[6] != "-" => self.pull_to(&inside(target), &argv[6], bound),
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

fn link_order(path: &str, target: &str) -> Value {
    json!({"state": "link", "at": at(), "path": path, "target": target})
}

const WANTS: &str = "/etc/systemd/system/sockets.target.wants";
const MAIL: &str = "/etc/systemd/system/sockets.target.wants/mail.socket";

fn systemd(incus: &Incus) {
    for folder in ["/etc", "/etc/systemd", "/etc/systemd/system", WANTS] {
        incus.folder(folder, 0o755);
    }
}

#[test]
fn a_link_at_is_made_when_missing_replaced_when_its_target_differs_and_kept_when_it_matches() {
    let incus = Incus::new();
    systemd(&incus);
    // Missing: its parent is read as a folder, the link is made with its operands after `--`, and read back.
    assert_eq!(code(file_ensure(&incus, &link_order(MAIL, "/etc/systemd/system/mail.socket"))), Ok(1));
    assert_eq!(incus.entry(MAIL), Some(Entry::Link { target: "/etc/systemd/system/mail.socket".to_owned() }));
    assert_eq!(incus.verbs(), [format!("probe {WANTS}"), format!("probe {MAIL}"), format!("create {MAIL}"), format!("probe {MAIL}"), format!("held {MAIL}")]);
    let create = incus.calls().into_iter().find(|argv| argv[4] == "create").expect("a create");
    assert_eq!(create, ["/usr/bin/incus", "--project", "copies", "file", "create", "--type=symlink", "--force", "--", &format!("copy-1{MAIL}"), "/etc/systemd/system/mail.socket"]);
    // The same target: the parent and one archive pull, nothing changes.
    incus.reset();
    assert_eq!(code(file_ensure(&incus, &link_order(MAIL, "/etc/systemd/system/mail.socket"))), Ok(0));
    assert_eq!(incus.verbs(), [format!("probe {WANTS}"), format!("probe {MAIL}"), format!("held {MAIL}")]);
    // Another target, relative with leading `..`: the parent is checked again, and the link replaced.
    incus.reset();
    assert_eq!(code(file_ensure(&incus, &link_order(MAIL, "../mail.socket"))), Ok(1));
    assert_eq!(incus.entry(MAIL), Some(Entry::Link { target: "../mail.socket".to_owned() }));
    assert_eq!(
        incus.verbs(),
        [format!("probe {WANTS}"), format!("probe {MAIL}"), format!("held {MAIL}"), format!("create {MAIL}"), format!("probe {MAIL}"), format!("held {MAIL}")]
    );
    // Every link pull is bounded to 4 KiB and one byte.
    let pulls: Vec<_> = incus.bounded().into_iter().filter(|(_, argv)| argv[4] == "pull" && !argv[7].ends_with("/none/held")).collect();
    assert!(!pulls.is_empty() && pulls.iter().all(|(bound, _)| *bound == Some(4097)), "{pulls:?}");
}

#[test]
fn a_link_at_that_reads_back_another_target_fails() {
    let incus = Incus::new();
    systemd(&incus);
    *incus.link_fault.borrow_mut() = true;
    assert_eq!(code(file_ensure(&incus, &link_order(MAIL, "/etc/systemd/system/mail.socket"))), Err("file.ensure_failed"));
}

#[test]
fn a_link_at_never_replaces_a_file_or_a_folder_and_needs_a_folder_parent_to_make_or_replace() {
    let incus = Incus::new();
    systemd(&incus);
    incus.file("/etc/systemd/system/sockets.target.wants/held.socket", b"x", 0, 0, 0o644);
    incus.folder("/etc/systemd/system/sockets.target.wants/dir.socket", 0o755);
    // A `.wants` folder that is a link: an existing link below it is not replaced, and none is made there.
    incus.folder("/srv", 0o755);
    incus.folder("/srv/elsewhere", 0o755);
    incus.link("/etc/systemd/system/linked.wants", "/srv/elsewhere");
    incus.link("/srv/elsewhere/old.socket", "/x");
    incus.link("/etc/systemd/system/linked.wants/old.socket", "/x");
    for path in [
        "/etc/systemd/system/sockets.target.wants/held.socket",
        "/etc/systemd/system/sockets.target.wants/dir.socket",
        "/etc/systemd/system/missing.wants/new.socket",
        "/etc/systemd/system/linked.wants/old.socket",
        "/etc/systemd/system/linked.wants/new.socket",
    ] {
        incus.reset();
        assert_eq!(code(file_ensure(&incus, &link_order(path, "/target"))), Err("file.ensure_failed"), "{path}");
        assert!(!incus.verbs().iter().any(|verb| verb.starts_with("create")), "{path}");
    }
    assert_eq!(incus.entry("/etc/systemd/system/sockets.target.wants/held.socket"), Some(Entry::File { bytes: b"x".to_vec(), uid: 0, gid: 0, mode: 0o644 }));
}

#[test]
fn a_link_at_refuses_paths_outside_its_scope_and_targets_the_client_would_change_before_any_call() {
    let incus = Incus::new();
    let long = format!("/home/agent/.claude/{}", "l".repeat(256));
    for (path, target) in [
        // Outside the admitted folders, a `.git` or `hooks` component, or a component over 255 bytes.
        ("/home/agent/project/.git/hooks/pre-commit", "/t"),
        ("/home/agent/.claude/hooks/pre-commit", "/t"),
        ("/home/agent/.git/config", "/t"),
        ("/home/agent/project/file", "/t"),
        ("/home/agent/.claude", "/t"),
        ("/etc/passwd", "/t"),
        ("/etc/systemd/system/mail.socket", "/t"),
        ("/etc/systemd/system/x.wants/a/b", "/t"),
        ("/usr/local/bin/tool", "/t"),
        ("/root/../etc/x", "/t"),
        (long.as_str(), "/t"),
        // Targets the client would read as an option or clean into another spelling.
        (MAIL, "-dash"),
        (MAIL, "./new.socket"),
        (MAIL, "a//b"),
        (MAIL, "a/./b"),
        (MAIL, "a/"),
        (MAIL, "a/../b"),
        (MAIL, "/../x"),
        (MAIL, "/"),
        (MAIL, ""),
        (MAIL, "a\nb"),
    ] {
        assert_eq!(code(file_ensure(&incus, &link_order(path, target))), Err("host.input_invalid"), "{path} -> {target}");
    }
    for input in [
        json!({"state": "link", "at": at(), "path": MAIL, "target": "/t", "user": "root", "group": "root"}),
        json!({"state": "link", "at": at(), "path": MAIL, "target": "/t", "owner": {"uid": 0, "gid": 0}}),
        json!({"state": "link", "at": {"instance": {"project": "copies", "name": "copy_1"}}, "path": MAIL, "target": "/t"}),
        json!({"state": "link", "at": null, "path": MAIL, "target": "/t"}),
    ] {
        assert_eq!(code(file_ensure(&incus, &input)), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
    // The admitted folders: a trust link, and links in a home's dot folders.
    for path in ["/etc/ssl/certs/ca.pem", "/home/agent/.claude/CLAUDE.md", "/home/agent/.agents/skills", "/root/.config/tool"] {
        let incus = Incus::new();
        let parent = path.rsplit_once('/').expect("a parent").0;
        let mut folder = String::new();
        for part in parent.split('/').skip(1) {
            folder = format!("{folder}/{part}");
            incus.folder(&folder, 0o755);
        }
        assert_eq!(code(file_ensure(&incus, &link_order(path, "../target"))), Ok(1), "{path}");
    }
    // Without `at` the Node's link form runs: names, not ids, and no `incus` call.
    let node = json!({"state": "link", "path": "/tmp/node-link", "target": "/etc/hosts", "user": "root", "group": "root"});
    let _ = file_ensure(&incus, &node);
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

fn hostname_order(name: &str) -> Value {
    json!({"hostname": name, "at": at()})
}

fn queries() -> [String; 2] {
    ["query".to_owned(), "query".to_owned()]
}

#[test]
fn hostname_at_renames_a_new_file_over_etc_hostname_and_sets_the_kernel_name_in_the_init_uts_namespace() {
    let incus = Incus::new();
    incus.folder("/etc", 0o755);
    incus.file("/etc/hostname", b"copy-1\n", 0, 0, 0o644);
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Ok(2));
    assert_eq!(incus.entry("/etc/hostname"), Some(Entry::File { bytes: b"task-6611\n".to_vec(), uid: 0, gid: 0, mode: 0o644 }));
    assert_eq!(*incus.uts.borrow(), "task-6611");
    let verbs = incus.verbs();
    assert_eq!(verbs[..4], [queries().to_vec(), vec!["probe /etc/hostname".to_owned(), "held /etc/hostname".to_owned()]].concat()[..]);
    assert!(verbs[4].starts_with("push /etc/.hostname."), "{verbs:?}");
    assert_eq!(verbs[5..], [vec!["probe /etc/hostname".to_owned(), "held /etc/hostname".to_owned()], queries().to_vec()].concat()[..]);
    // The new file is renamed over the entry under the init's root; nothing is left beside it.
    let renames = incus.renames.borrow().clone();
    assert_eq!(renames.len(), 1);
    assert!(renames[0].starts_with("4242 /etc .hostname.") && renames[0].ends_with(" hostname"), "{renames:?}");
    assert!(incus.entries.borrow().keys().all(|path| !path.starts_with("/etc/.hostname")));
    assert_eq!(*incus.joined.borrow(), [4242, 4242, 4242]);
    // Every hostname pull is bounded to 256 bytes and one byte.
    let pulls: Vec<_> = incus.bounded().into_iter().filter(|(_, argv)| argv[4] == "pull").collect();
    assert!(pulls.len() == 4 && pulls.iter().all(|(bound, _)| *bound == Some(257)), "{pulls:?}");
    // A repeat changes nothing; a file with another owner and mode keeps them in the new file.
    incus.reset();
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Ok(0));
    assert!(!incus.verbs().iter().any(|verb| verb.starts_with("push")));
    incus.file("/etc/hostname", b"old\n", 1000, 1000, 0o600);
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Ok(1));
    assert_eq!(incus.entry("/etc/hostname"), Some(Entry::File { bytes: b"task-6611\n".to_vec(), uid: 1000, gid: 1000, mode: 0o600 }));
    // A missing file is made 0:0 0644.
    incus.entries.borrow_mut().remove("/etc/hostname");
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Ok(1));
    assert_eq!(incus.entry("/etc/hostname"), Some(Entry::File { bytes: b"task-6611\n".to_vec(), uid: 0, gid: 0, mode: 0o644 }));
}

#[test]
fn hostname_at_refuses_before_any_change_a_link_a_folder_a_large_file_a_vm_and_a_shared_namespace() {
    let unchanged = |incus: &Incus| {
        assert!(!incus.verbs().iter().any(|verb| verb.starts_with("push")), "{:?}", incus.verbs());
        assert!(incus.renames.borrow().is_empty());
        assert_eq!(*incus.uts.borrow(), "copy-1");
    };
    let incus = Incus::new();
    incus.folder("/etc", 0o755);
    incus.link("/etc/hostname", "/run/hostname");
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.state_ambiguous"));
    unchanged(&incus);
    incus.folder("/etc/hostname", 0o755);
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.state_ambiguous"));
    unchanged(&incus);
    incus.file("/etc/hostname", &[b'a'; 300], 0, 0, 0o644);
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.state_ambiguous"));
    unchanged(&incus);
    // A virtual machine: refused on its type, before its state, its files or any namespace.
    let incus = Incus::new();
    *incus.kind.borrow_mut() = "virtual-machine";
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"));
    assert_eq!(incus.verbs(), ["query"]);
    assert!(incus.joined.borrow().is_empty());
    // An init in the executor's own UTS or mount namespace.
    for kind in ["uts", "mnt"] {
        let incus = Incus::new();
        incus.folder("/etc", 0o755);
        incus.file("/etc/hostname", b"copy-1\n", 0, 0, 0o644);
        *incus.shared.borrow_mut() = Some(kind);
        assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"), "{kind}");
        assert_eq!(incus.verbs(), queries(), "{kind}");
        assert!(incus.joined.borrow().is_empty());
    }
    // A stopped instance.
    let incus = Incus::new();
    *incus.status.borrow_mut() = "Stopped";
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"));
    assert!(incus.joined.borrow().is_empty());
}

#[test]
fn hostname_at_fails_a_rename_a_kernel_set_a_read_back_and_an_init_that_changed() {
    let setup = || {
        let incus = Incus::new();
        incus.folder("/etc", 0o755);
        incus.file("/etc/hostname", b"copy-1\n", 0, 0, 0o644);
        incus
    };
    // A rename that fails leaves the old file, and the new one is deleted.
    let incus = setup();
    *incus.rename_fails.borrow_mut() = true;
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"));
    assert_eq!(incus.entry("/etc/hostname"), Some(Entry::File { bytes: b"copy-1\n".to_vec(), uid: 0, gid: 0, mode: 0o644 }));
    assert!(incus.entries.borrow().keys().all(|path| !path.starts_with("/etc/.hostname")));
    // `sethostname` in the namespace fails, or the name does not hold.
    let incus = setup();
    *incus.uts_fault.borrow_mut() = Some("fails");
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"));
    let incus = setup();
    *incus.uts_fault.borrow_mut() = Some("lost");
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.not_converged"));
    // An init that restarted between the first and the last query.
    let incus = setup();
    *incus.uts.borrow_mut() = "task-6611".to_owned();
    *incus.pids.borrow_mut() = vec![4242, 5151];
    assert_eq!(code(hostname_ensure(&incus, &hostname_order("task-6611"))), Err("hostname.ensure_failed"));
    // Orders outside the shape are refused before any call.
    let incus = Incus::new();
    for input in [
        json!({"hostname": "Upper", "at": at()}),
        json!({"hostname": "ok", "at": null}),
        json!({"hostname": "ok", "at": {"instance": {"project": "copies", "name": "copy_1"}}}),
        json!({"hostname": "ok", "at": at(), "path": "/etc/hostname"}),
    ] {
        assert_eq!(code(hostname_ensure(&incus, &input)), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

fn proof_key() -> crypto_box::SecretKey {
    crypto_box::SecretKey::from([5; 32])
}

fn sealed_order(path: &str) -> Value {
    use base64::Engine as _;
    json!({"path": path, "at": at(), "content": {"offset": 0, "length": 32768},
        "seal_to": base64::engine::general_purpose::STANDARD.encode(proof_key().public_key().as_bytes())})
}

const SECRET: &[u8] = b"DB_PASSWORD=marker-7f3a\n";

#[test]
fn file_read_sealed_at_pulls_one_bounded_plain_file_and_answers_it_sealed() {
    use base64::Engine as _;
    let incus = Incus::new();
    incus.folder("/srv", 0o755);
    incus.file("/srv/.env", SECRET, 1000, 1000, 0o640);
    let read = file_read(&incus, &sealed_order("/srv/.env")).expect("a read");
    let text = serde_json::to_string(&read).expect("JSON");
    assert!(!text.contains("marker-7f3a") && !text.contains(&base64::engine::general_purpose::STANDARD.encode(SECRET)), "{text}");
    let value: Value = serde_json::from_str(&text).expect("JSON");
    let sealed = base64::engine::general_purpose::STANDARD.decode(value["content"]["sealed"].as_str().expect("sealed")).expect("base64");
    assert_eq!(proof_key().unseal(&sealed).expect("opens"), SECRET);
    // One probe and one plain pull, never `--archive`, each bounded to 1 MiB and one byte for its whole transfer.
    assert_eq!(incus.verbs(), ["probe /srv/.env", "pull /srv/.env"]);
    assert!(incus.bounds.borrow().iter().all(|bound| *bound == Some(1024 * 1024 + 1)));
}

#[test]
fn file_read_sealed_at_fails_with_a_detail_that_quotes_nothing_from_the_guest() {
    let marker = "DB_PASSWORD=marker-7f3a";
    let leak: &'static str = Box::leak(format!("Error: {marker}").into_boxed_str());
    for (fault, setup) in [
        (Some(Fault::Probe(leak)), "a file"),
        (Some(Fault::Held(leak)), "a file"),
        (None, "a folder"),
        (None, "a large file"),
    ] {
        let incus = Incus::new();
        incus.folder("/srv", 0o755);
        match setup {
            "a folder" => incus.folder("/srv/.env", 0o755),
            "a large file" => incus.file("/srv/.env", &vec![b'x'; 2 * 1024 * 1024], 0, 0, 0o644),
            _ => incus.file("/srv/.env", SECRET, 0, 0, 0o644),
        }
        *incus.fault.borrow_mut() = fault.clone();
        let failure = file_read(&incus, &sealed_order("/srv/.env")).expect_err("a failure");
        assert_eq!(failure.code, "file.read_failed", "{fault:?} {setup}");
        assert!(failure.detail.starts_with("the sealed read failed at "), "{}", failure.detail);
        assert!(!failure.detail.contains("marker") && !failure.detail.contains("/srv"), "{}", failure.detail);
        assert_eq!(staging_left(&incus), 0, "no staging stays");
    }
}

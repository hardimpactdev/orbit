//! `file.ensure` and `account.read` with `at`, against a recording system that answers `incus file` as the Incus daemon and
//! its client do: every call is kept, a path inside the instance is a map entry with its owner and mode, a push writes its
//! standard input there, and `pull --archive` copies a file to the Node with what it holds.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    File { bytes: Vec<u8>, uid: u32, gid: u32, mode: u32 },
    Folder,
}

struct Incus {
    root: tempfile::TempDir,
    /// Every `incus` call, as it ran.
    calls: RefCell<Vec<Vec<String>>>,
    /// What the instance holds, by path.
    entries: RefCell<BTreeMap<String, Entry>>,
    /// The owner and mode `pull --archive` gave each copy on the Node; a test runs as no user that could set them.
    pulled: RefCell<BTreeMap<PathBuf, (u32, u32, u32)>>,
}

impl Incus {
    fn new() -> Self {
        let incus = Self { root: tempfile::tempdir().expect("a scratch root"), calls: RefCell::default(), entries: RefCell::default(), pulled: RefCell::default() };
        std::fs::create_dir_all(incus.path("/tmp")).expect("tmp");
        std::fs::create_dir_all(incus.path("/var/scratch")).expect("scratch");
        std::fs::write(incus.path("/var/scratch/base.bundle"), b"bundle").expect("bundle");
        incus
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }

    /// The verbs of every call, such as `pull --archive` or `push`.
    fn verbs(&self) -> Vec<String> {
        self.calls().iter().map(|argv| if argv[5] == "--archive" { "pull --archive".to_owned() } else { argv[4].clone() }).collect()
    }

    fn file(&self, path: &str, bytes: &[u8], uid: u32, gid: u32, mode: u32) {
        self.entries.borrow_mut().insert(path.to_owned(), Entry::File { bytes: bytes.to_vec(), uid, gid, mode });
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
        self.calls.borrow_mut().push(argv.to_vec());
        let inside = |target: &str| target.strip_prefix("copy-1").expect("the instance").to_owned();
        let flag = |name: &str| argv.iter().position(|part| part == name).map(|at| argv[at + 1].clone()).expect("a flag");
        let done = |stdout: Vec<u8>| Exit { code: Some(0), stdout, stderr: Vec::new() };
        let error = |message: &str| Exit { code: Some(1), stdout: Vec::new(), stderr: format!("Error: {message}\n").into_bytes() };
        let mut entries = self.entries.borrow_mut();
        Ok(match (argv[4].as_str(), argv[5].as_str()) {
            ("push", _) => {
                let (uid, gid, mode) = (flag("--uid").parse().expect("uid"), flag("--gid").parse().expect("gid"), u32::from_str_radix(&flag("--mode"), 8).expect("mode"));
                entries.insert(inside(argv.last().expect("a target")), Entry::File { bytes: stdin.expect("content on standard input").to_vec(), uid, gid, mode });
                done(Vec::new())
            }
            ("create", _) => {
                entries.insert(inside(argv.last().expect("a target")), Entry::Folder);
                done(Vec::new())
            }
            ("delete", _) => match entries.remove(&inside(&argv[6])) {
                Some(_) => done(Vec::new()),
                None => error("file does not exist"),
            },
            ("pull", "--archive") => match entries.get(&inside(&argv[6])) {
                Some(Entry::File { bytes, uid, gid, mode }) => {
                    let copy = PathBuf::from(&argv[7]);
                    std::fs::write(&copy, bytes).expect("the pulled copy");
                    self.pulled.borrow_mut().insert(copy, (*uid, *gid, *mode));
                    done(Vec::new())
                }
                Some(Entry::Folder) => {
                    std::fs::create_dir(&argv[7]).expect("the pulled tree");
                    done(Vec::new())
                }
                None => error("file does not exist"),
            },
            ("pull", target) => match entries.get(&inside(target)) {
                Some(Entry::File { bytes, .. }) => done(bytes.clone()),
                Some(Entry::Folder) => error("--recursive/-r is required when pulling directories"),
                None => error("file does not exist"),
            },
            _ => error("unexpected"),
        })
    }

    fn owner_of(&self, path: &Path) -> Result<(u32, u32, u32), String> {
        self.pulled.borrow().get(path).copied().ok_or_else(|| format!("no copy {}", path.display()))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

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

/// The one argument of a `pull --archive`, the private copy on the Node, which differs on every call.
fn copy_of(argv: &[String]) -> String {
    argv[7].clone()
}

#[test]
fn a_node_file_is_read_with_its_owner_pushed_from_standard_input_and_read_back() {
    let incus = Incus::new();
    assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(1));
    let calls = incus.calls();
    let pull = |argv: &[String]| strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "--archive", "copy-1/tmp/scratch/base.bundle", &copy_of(argv)]);
    assert_eq!(
        calls,
        [
            pull(&calls[0]),
            strings(&["/usr/bin/incus", "--project", "copies", "file", "push", "--uid", "0", "--gid", "2750", "--mode", "0640", "-", "copy-1/tmp/scratch/base.bundle"]),
            pull(&calls[2]),
        ]
    );
    // Each copy is read in a private folder of its own under the Node's /tmp, and none is left behind.
    assert!(copy_of(&calls[0]).starts_with(&incus.path("/tmp/incus-file-").display().to_string()));
    assert_eq!(std::fs::read_dir(incus.path("/tmp")).expect("tmp").count(), 0);
    assert_eq!(incus.entries.borrow().get("/tmp/scratch/base.bundle"), Some(&Entry::File { bytes: b"bundle".to_vec(), uid: 0, gid: 2750, mode: 0o640 }));
}

#[test]
fn a_file_that_holds_the_content_owner_and_mode_answers_0_and_any_difference_writes_it_again() {
    let incus = Incus::new();
    incus.file("/tmp/scratch/base.bundle", b"bundle", 0, 2750, 0o640);
    assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(0));
    assert_eq!(incus.verbs(), ["pull --archive"]);

    for (bytes, uid, gid, mode) in [(&b"older"[..], 0, 2750, 0o640), (b"bundle", 1000, 2750, 0o640), (b"bundle", 0, 0, 0o640), (b"bundle", 0, 2750, 0o644)] {
        incus.file("/tmp/scratch/base.bundle", bytes, uid, gid, mode);
        incus.calls.borrow_mut().clear();
        assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(1), "{uid} {gid} {mode:o}");
        assert_eq!(incus.verbs(), ["pull --archive", "push", "pull --archive"]);
        assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")), Ok(0));
    }
}

#[test]
fn a_folder_where_a_file_is_asked_for_fails_and_its_tree_copy_is_removed() {
    let incus = Incus::new();
    incus.entries.borrow_mut().insert("/tmp/scratch/base.bundle".to_owned(), Entry::Folder);
    assert_eq!(file_ensure(&incus, &bundle(0, 2750, "0640")).map_err(|failure| failure.code), Err("file.ensure_failed"));
    assert_eq!(incus.verbs(), ["pull --archive"]);
    assert_eq!(std::fs::read_dir(incus.path("/tmp")).expect("tmp").count(), 0);
}

#[test]
fn a_missing_folder_is_made_with_incus_file_create_and_numeric_ids_and_a_present_one_answers_0() {
    let incus = Incus::new();
    let input = json!({"state": "directory", "at": at(), "path": "/tmp/scratch", "owner": {"uid": 0, "gid": 2750, "mode": "755"}});
    assert_eq!(file_ensure(&incus, &input), Ok(1));
    let pull = strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/tmp/scratch", "-"]);
    assert_eq!(
        incus.calls(),
        [pull.clone(), strings(&["/usr/bin/incus", "--project", "copies", "file", "create", "--type", "directory", "--uid", "0", "--gid", "2750", "--mode", "0755", "copy-1/tmp/scratch"]), pull]
    );
    assert_eq!(file_ensure(&incus, &input), Ok(0));
    assert_eq!(incus.calls().len(), 4);

    incus.file("/tmp/scratch", b"", 0, 0, 0o644);
    assert_eq!(file_ensure(&incus, &input).map_err(|failure| failure.code), Err("file.ensure_failed"));
}

#[test]
fn a_tree_inside_an_instance_goes_with_incus_file_delete_force_and_a_missing_one_is_no_change() {
    let incus = Incus::new();
    incus.entries.borrow_mut().insert("/tmp/scratch".to_owned(), Entry::Folder);
    let input = json!({"state": "absent", "at": at(), "path": "/tmp/scratch", "recursive": true});
    assert_eq!(file_ensure(&incus, &input), Ok(1));
    assert_eq!(file_ensure(&incus, &input), Ok(0));
    let delete = strings(&["/usr/bin/incus", "--project", "copies", "file", "delete", "--force", "copy-1/tmp/scratch"]);
    assert_eq!(incus.calls(), [delete.clone(), delete]);
}

#[test]
fn a_node_file_that_no_longer_hashes_to_its_digest_is_not_pushed() {
    let incus = Incus::new();
    let mut input = bundle(0, 2750, "0640");
    input["source_sha256"] = json!(sha256(b"other"));
    assert_eq!(file_ensure(&incus, &input).map_err(|failure| failure.code), Err("file.source_mismatch"));
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn orders_outside_the_shape_are_refused_before_any_call() {
    let incus = Incus::new();
    let owner = json!({"uid": 0, "gid": 0, "mode": "0640"});
    let refused = [
        // A Node file is a content source only for a path inside an instance.
        json!({"state": "file", "path": "/tmp/base.bundle", "content": {"node_file": "/var/scratch/base.bundle"}, "owner": {"user": "root", "group": "root", "mode": "0640"}}),
        // `incus file delete --force` takes a folder's content too: the order must say so.
        json!({"state": "absent", "at": at(), "path": "/tmp/scratch"}),
        json!({"state": "absent", "at": at(), "path": "/tmp/scratch", "recursive": false}),
        json!({"state": "directory", "at": {"instance": {"project": "copies", "name": "copy_1"}}, "path": "/tmp/scratch", "owner": owner}),
        json!({"state": "directory", "at": {"instance": {"project": "-copies", "name": "copy-1"}}, "path": "/tmp/scratch", "owner": owner}),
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
        assert_eq!(file_ensure(&incus, &input).map_err(|failure| failure.code), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(incus.calls(), Vec::<Vec<String>>::new());
}

#[test]
fn account_read_inside_an_instance_parses_its_own_files_through_incus_file_pull() {
    let incus = Incus::new();
    incus.file("/etc/passwd", b"root:x:0:0:root:/root:/bin/bash\nagent:x:1000:2750:Agent:/home/agent:/bin/bash\n", 0, 0, 0o644);
    incus.file("/etc/group", b"root:x:0:\nagent:x:2750:\n", 0, 0, 0o644);
    let read = |user: &str| account_read(&incus, &json!({"user": user, "at": at()})).map(|answer| serde_json::to_value(answer).expect("json")).map_err(|failure| failure.code);
    assert_eq!(read("agent"), Ok(json!({"state": "present", "user": "agent", "uid": 1000, "gid": 2750, "group": "agent", "home": "/home/agent"})));
    assert_eq!(
        incus.calls(),
        [
            strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/etc/passwd", "-"]),
            strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/etc/group", "-"]),
        ]
    );
    assert_eq!(read("ghost"), Ok(json!({"state": "absent"})));
    // A primary group the instance does not hold, or no account file, is no answer.
    incus.file("/etc/group", b"root:x:0:\n", 0, 0, 0o644);
    assert_eq!(read("agent"), Err("account.read_failed"));
    incus.entries.borrow_mut().remove("/etc/passwd");
    assert_eq!(read("agent"), Err("account.read_failed"));
    let bad = json!({"user": "agent", "at": {"instance": {"project": "copies", "name": "copy-1/../x"}}});
    assert_eq!(account_read(&incus, &bad).map_err(|failure| failure.code), Err("host.input_invalid"));
}

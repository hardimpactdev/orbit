//! `file.ensure` and `account.read` with `at`, against a recording system that answers `incus file` as the Incus daemon does:
//! every call is kept, a path inside the instance is a map entry, and a push writes its standard input there.

use std::cell::RefCell;
use std::collections::BTreeMap;

use serde_json::{json, Value};

use super::*;

struct Incus {
    root: tempfile::TempDir,
    /// Every `incus` call, as it ran.
    calls: RefCell<Vec<Vec<String>>>,
    /// The files inside the instance, by path.
    files: RefCell<BTreeMap<String, Vec<u8>>>,
}

impl Incus {
    fn new() -> Self {
        Self { root: tempfile::tempdir().expect("a scratch root"), calls: RefCell::default(), files: RefCell::default() }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.borrow().clone()
    }
}

impl System for Incus {
    fn root(&self) -> &std::path::Path {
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
        let path = |target: &str| target.strip_prefix("copy-1").expect("the instance").to_owned();
        let done = || Exit { code: Some(0), ..Exit::default() };
        let missing = || Exit { code: Some(1), stdout: Vec::new(), stderr: b"Error: file does not exist\n".to_vec() };
        let target = argv.last().expect("a target");
        let mut files = self.files.borrow_mut();
        Ok(match argv[4].as_str() {
            "push" => {
                files.insert(path(target), stdin.expect("content on standard input").to_vec());
                done()
            }
            "create" => done(),
            "delete" if files.remove(&path(target)).is_some() => done(),
            "pull" => match files.get(&path(&argv[5])) {
                Some(bytes) => Exit { code: Some(0), stdout: bytes.clone(), stderr: Vec::new() },
                None => missing(),
            },
            _ => missing(),
        })
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

#[test]
fn a_folder_inside_an_instance_is_made_with_incus_file_create_and_numeric_ids() {
    let incus = Incus::new();
    let input = json!({"state": "directory", "at": at(), "path": "/tmp/scratch", "owner": {"uid": 0, "gid": 2750, "mode": "755"}});
    assert_eq!(file_ensure(&incus, &input), Ok(1));
    assert_eq!(incus.calls(), [strings(&["/usr/bin/incus", "--project", "copies", "file", "create", "--type", "directory", "--uid", "0", "--gid", "2750", "--mode", "0755", "copy-1/tmp/scratch"])]);
}

#[test]
fn a_node_file_is_pushed_from_standard_input_and_pulled_back() {
    let incus = Incus::new();
    std::fs::create_dir_all(incus.path("/var/scratch")).expect("scratch");
    std::fs::write(incus.path("/var/scratch/base.bundle"), b"bundle").expect("bundle");
    let order = |digest: &[u8]| {
        json!({
            "state": "file", "at": at(), "path": "/tmp/scratch/base.bundle",
            "content": {"node_file": "/var/scratch/base.bundle"}, "source_sha256": sha256(digest),
            "owner": {"uid": 0, "gid": 2750, "mode": "0640"},
        })
    };
    assert_eq!(file_ensure(&incus, &order(b"bundle")), Ok(1));
    assert_eq!(
        incus.calls(),
        [
            strings(&["/usr/bin/incus", "--project", "copies", "file", "push", "--uid", "0", "--gid", "2750", "--mode", "0640", "-", "copy-1/tmp/scratch/base.bundle"]),
            strings(&["/usr/bin/incus", "--project", "copies", "file", "pull", "copy-1/tmp/scratch/base.bundle", "-"]),
        ]
    );
    assert_eq!(incus.files.borrow().get("/tmp/scratch/base.bundle").map(Vec::as_slice), Some(&b"bundle"[..]));
    // The Node file's digest is the content's: a file that no longer hashes to it is not pushed.
    assert_eq!(file_ensure(&incus, &order(b"other")).map_err(|failure| failure.code), Err("file.source_mismatch"));
    assert_eq!(incus.calls().len(), 2);
}

#[test]
fn a_tree_inside_an_instance_goes_with_incus_file_delete_force_and_a_missing_one_is_no_change() {
    let incus = Incus::new();
    incus.files.borrow_mut().insert("/tmp/scratch".to_owned(), Vec::new());
    let input = json!({"state": "absent", "at": at(), "path": "/tmp/scratch", "recursive": true});
    assert_eq!(file_ensure(&incus, &input), Ok(1));
    assert_eq!(file_ensure(&incus, &input), Ok(0));
    let delete = strings(&["/usr/bin/incus", "--project", "copies", "file", "delete", "--force", "copy-1/tmp/scratch"]);
    assert_eq!(incus.calls(), [delete.clone(), delete]);
}

#[test]
fn orders_outside_the_shape_are_refused_before_any_call() {
    let incus = Incus::new();
    std::fs::create_dir_all(incus.path("/var/scratch")).expect("scratch");
    std::fs::write(incus.path("/var/scratch/base.bundle"), b"bundle").expect("bundle");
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
    incus.files.borrow_mut().insert("/etc/passwd".to_owned(), b"root:x:0:0:root:/root:/bin/bash\nagent:x:1000:2750:Agent:/home/agent:/bin/bash\n".to_vec());
    incus.files.borrow_mut().insert("/etc/group".to_owned(), b"root:x:0:\nagent:x:2750:\n".to_vec());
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
    incus.files.borrow_mut().insert("/etc/group".to_owned(), b"root:x:0:\n".to_vec());
    assert_eq!(read("agent"), Err("account.read_failed"));
    incus.files.borrow_mut().remove("/etc/passwd");
    assert_eq!(read("agent"), Err("account.read_failed"));
    let bad = json!({"user": "agent", "at": {"instance": {"project": "copies", "name": "copy-1/../x"}}});
    assert_eq!(account_read(&incus, &bad).map_err(|failure| failure.code), Err("host.input_invalid"));
}

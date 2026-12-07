//! `file.read` `seal_to` and `filesystem`, and `hostname.ensure` with `at`, acting inside a verified local container: a scratch root holds the container's `/proc/<pid>` (its `cgroup`, `ns/mnt`, `ns/uts` and `root`) and the
//! executor's `/proc/self/ns`, and `incus query` answers the instance, the server and the state.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{file_read, strings, Exit, System};

const PID: u32 = 4242;

/// What a test runs on one state query.
type Hook = fn(&Box);

struct Box {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
    /// What `incus query` answers: the instance's `type` and `location`, the server's name and whether it is clustered.
    kind: &'static str,
    location: &'static str,
    clustered: bool,
    status: &'static str,
    /// One pid per state query; the last stays.
    pids: RefCell<Vec<u32>>,
    /// The state queries so far, and what runs on the `n`th, before it answers.
    states: std::cell::Cell<usize>,
    hook: std::cell::Cell<Option<(usize, Hook)>>,
}

impl Box {
    fn new() -> Self {
        let made = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            calls: RefCell::default(),
            kind: "container",
            location: "none",
            clustered: false,
            status: "Running",
            pids: RefCell::new(vec![PID]),
            states: std::cell::Cell::new(0),
            hook: std::cell::Cell::new(None),
        };
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                made.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        for process in ["4242", "5151"] {
            made.write(
                &format!("/proc/{process}/cgroup"),
                b"0::/lxc.payload.copies_copy-1/init.scope\n",
            );
        }
        for folder in ["etc", "run/key", "srv"] {
            std::fs::create_dir_all(made.guest(&format!("/{folder}"))).expect("a folder");
        }
        made
    }

    fn path(&self, path: &str) -> PathBuf {
        System::path(self, path)
    }

    /// A path inside the container, as this host sees it.
    fn guest(&self, path: &str) -> PathBuf {
        self.path(&format!("/proc/{PID}/root{path}"))
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(path, bytes).expect("write");
    }
}

impl System for Box {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if argv
            == strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1?project=copies",
            ])
        {
            return Ok(
                json!({"type": self.kind, "status": self.status, "location": self.location})
                    .to_string(),
            );
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(json!({"environment": {"server_name": "beast", "server_clustered": self.clustered}}).to_string());
        }
        if argv
            != strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1/state?project=copies",
            ])
        {
            return Err(format!("unexpected {argv:?}"));
        }
        self.states.set(self.states.get() + 1);
        if let Some((_, hook)) = self.hook.get().filter(|(at, _)| *at == self.states.get()) {
            hook(self);
        }
        let mut pids = self.pids.borrow_mut();
        let pid = if pids.len() > 1 {
            pids.remove(0)
        } else {
            pids[0]
        };
        Ok(json!({"status": self.status, "pid": pid}).to_string())
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        Err(format!("no incus file call may run: {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

#[test]
fn file_read_filesystem_at_crosses_no_link_and_reads_the_entry_itself() {
    let made = Box::new();
    let read = |path: &str| {
        file_read(
            &made,
            &json!({"path": path, "filesystem": true, "at": at()}),
        )
        .map(|read| serde_json::to_value(read).expect("JSON"))
        .map_err(|failure| failure.code)
    };
    assert!(read("/run/key").expect("present")["filesystem"].is_string());
    assert_eq!(read("/run/missing"), Ok(json!({"state": "absent"})));
    std::os::unix::fs::symlink("/run/key", made.guest("/run/link")).expect("a link");
    assert_eq!(
        read("/run/link"),
        Ok(json!({"state": "present", "type": "symlink"}))
    );
    assert_eq!(read("/run/link/x"), Err("file.read_failed"));
}

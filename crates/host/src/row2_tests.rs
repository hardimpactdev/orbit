//! `file.read` with `filesystem`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{file_read, strings, Exit, System};

/// A scratch root and `incus query` answers of one instance.
struct Host {
    root: tempfile::TempDir,
    pids: RefCell<Vec<u32>>,
    status: &'static str,
    calls: Rc<RefCell<Vec<Vec<String>>>>,
    clock: RefCell<Instant>,
    /// What `incus query` answers as the instance's `type`.
    kind: &'static str,
}

impl Host {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            pids: RefCell::new(vec![4242]),
            status: "Running",
            calls: Rc::default(),
            clock: RefCell::new(Instant::now()),
            kind: "container",
        }
        .with_namespaces()
    }

    /// Distinct namespace files for the executor and each init pid the tests use, as `/proc/<pid>/ns/<kind>` shows them.
    fn with_namespaces(self) -> Self {
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                self.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
            self.write(
                &format!("/proc/{process}/cgroup"),
                b"0::/lxc.payload.copies_copy-1/init.scope\n",
            );
            std::fs::create_dir_all(self.path(&format!("/proc/{process}/root"))).expect("a root");
        }
        self
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(path, bytes).expect("write");
    }
}

impl System for Host {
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
                json!({"type": self.kind, "status": self.status, "location": "none"}).to_string(),
            );
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(
                json!({"environment": {"server_name": "beast", "server_clustered": false}})
                    .to_string(),
            );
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
        self.calls.borrow_mut().push(argv.to_vec());
        Err(format!("unexpected {argv:?}"))
    }

    fn run_for(&self, _limit: Duration, argv: &[String]) -> Result<Exit, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        Err(format!("unexpected {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn now(&self) -> Instant {
        *self.clock.borrow()
    }

    fn sleep(&self, duration: Duration) {
        *self.clock.borrow_mut() += duration;
    }
}

fn answer(host: &Host, input: &Value) -> Result<String, &'static str> {
    file_read(host, input)
        .map(|read| serde_json::to_string(&read).expect("JSON"))
        .map_err(|failure| failure.code)
}

/// The file system type of a Node path, as the test reads it itself.
fn magic(path: &Path) -> u64 {
    u64::try_from(rustix::fs::statfs(path).expect("statfs").f_type)
        .expect("a positive magic number")
}

fn named(magic: u64) -> String {
    match magic {
        0x0102_1994 => "tmpfs".to_owned(),
        0xEF53 => "ext4".to_owned(),
        0x9123_683E => "btrfs".to_owned(),
        0x5846_5342 => "xfs".to_owned(),
        0x2FC1_2FC1 => "zfs".to_owned(),
        0x794C_7630 => "overlayfs".to_owned(),
        other => format!("{other:#x}"),
    }
}

/// The real root, for a read of the Node's own `/dev/shm`.
struct Real(Host);
impl System for Real {
    fn root(&self) -> &Path {
        Path::new("/")
    }
    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.0.run(seconds, argv)
    }
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.0.change(seconds, argv)
    }
    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.0.status(seconds, argv)
    }
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.0.run_clean(limit, argv)
    }
    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.0.blob(sha256)
    }
}

#[test]
fn file_read_filesystem_answers_the_type_of_the_file_system_that_holds_the_path() {
    let host = Host::new();
    host.write("/run/key/club", b"k");
    let expected = named(magic(host.root.path()));
    assert_eq!(
        answer(&host, &json!({"path": "/run/key", "filesystem": true})),
        Ok(format!(
            r#"{{"state":"present","filesystem":"{expected}"}}"#
        ))
    );
    assert_eq!(
        answer(&host, &json!({"path": "/run/missing", "filesystem": true})),
        Ok(json!({"state": "absent"}).to_string())
    );
    // A tmpfs on this host answers `tmpfs`, by its own magic number.
    if Path::new("/dev/shm").is_dir() && magic(Path::new("/dev/shm")) == 0x0102_1994 {
        let real = Real(Host::new());
        assert_eq!(
            file_read(&real, &json!({"path": "/dev/shm", "filesystem": true}))
                .map(|read| serde_json::to_value(read).expect("JSON"))
                .map_err(|f| f.code),
            Ok(json!({"state": "present", "filesystem": "tmpfs"}))
        );
    }
}

#[test]
fn file_read_filesystem_at_refuses_a_machine_that_is_not_a_container_with_its_own_mount_namespace()
{
    let at = json!({"instance": {"project": "copies", "name": "copy-1"}});
    // A virtual machine's state names the Node's QEMU process: refused before any pid is read or root opened.
    let mut vm = Host::new();
    vm.kind = "virtual-machine";
    vm.write("/proc/4242/root/run/key", b"k");
    assert_eq!(
        answer(&vm, &json!({"path": "/run", "filesystem": true, "at": at})),
        Err("file.read_failed")
    );
    assert_eq!(
        vm.calls.borrow().len(),
        1,
        "only the instance query: {:?}",
        vm.calls.borrow()
    );
    // An init in the executor's own mount namespace is refused.
    let shared = Host::new();
    shared.write("/proc/4242/root/run/key", b"k");
    std::fs::remove_file(shared.path("/proc/4242/ns/mnt")).expect("rm");
    std::fs::hard_link(
        shared.path("/proc/self/ns/mnt"),
        shared.path("/proc/4242/ns/mnt"),
    )
    .expect("the same namespace");
    assert_eq!(
        answer(
            &shared,
            &json!({"path": "/run", "filesystem": true, "at": at})
        ),
        Err("file.read_failed")
    );
}

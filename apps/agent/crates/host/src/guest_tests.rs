//! `file.read` `seal_to` and `filesystem`, and `hostname.ensure` with `at`, acting inside a verified local container: a scratch root holds the container's `/proc/<pid>` (its `cgroup`, `ns/mnt`, `ns/uts` and `root`) and the
//! executor's `/proc/self/ns`, and `incus query` answers the instance, the server and the state.

use std::cell::RefCell;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{file_read, hostname_ensure, strings, Exit, System};

const PID: u32 = 4242;

/// What a test runs on one state query.
type Hook = fn(&Box);
type CommandAnswer = fn(&Box, &[String]) -> Result<Exit, String>;


struct Box {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
    /// What `incus query` answers: the instance's `type` and `location`, the server's name and whether it is clustered.
    kind: &'static str,
    location: &'static str,
    clustered: bool,
    status: &'static str,
    config: Value,
    /// One pid per state query; the last stays.
    pids: RefCell<Vec<u32>>,
    /// The kernel name in the init's UTS namespace; `lost` drops a set.
    uts: RefCell<String>,
    lost: bool,
    /// The inode of each UTS namespace descriptor the kernel name was read or set through.
    joined: RefCell<Vec<u64>>,
    /// The state queries so far, and what runs on the `n`th, before it answers.
    states: std::cell::Cell<usize>,
    hook: std::cell::Cell<Option<(usize, Hook)>>,
    command: Option<CommandAnswer>,
    invocation: std::cell::Cell<u8>,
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
            config: json!({}),
            pids: RefCell::new(vec![PID]),
            uts: RefCell::new("old".to_owned()),
            lost: false,
            joined: RefCell::default(),
            states: std::cell::Cell::new(0),
            hook: std::cell::Cell::new(None),
            command: None,
            invocation: std::cell::Cell::new(1),
        };
        made.write("/proc/sys/kernel/random/boot_id", b"9d77ff10-6606-44f4-b5c3-927934dc8301\n");
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                made.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        for process in ["4242", "5151"] {
            made.write(&format!("/proc/{process}/cgroup"), b"0::/lxc.payload.copies_copy-1/init.scope\n");
            let stat = format!("{process} (init ) guest) S{} 98765\n", " 0".repeat(18));
            made.write(&format!("/proc/{process}/stat"), stat.as_bytes());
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

    fn queries(&self) -> usize {
        self.calls.borrow().len()
    }
}

impl System for Box {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if argv == strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1?project=copies"]) {
            return Ok(json!({"type": self.kind, "status": self.status, "location": self.location, "expanded_config": self.config}).to_string());
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(json!({"environment": {"server_name": "beast", "server_clustered": self.clustered}}).to_string());
        }
        if argv != strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"]) {
            return Err(format!("unexpected {argv:?}"));
        }
        self.states.set(self.states.get() + 1);
        if let Some((_, hook)) = self.hook.get().filter(|(at, _)| *at == self.states.get()) {
            hook(self);
        }
        let mut pids = self.pids.borrow_mut();
        let pid = if pids.len() > 1 { pids.remove(0) } else { pids[0] };
        Ok(json!({"status": self.status, "pid": pid}).to_string())
    }

    fn uts_hostname(&self, namespace: std::os::fd::BorrowedFd<'_>, name: Option<&str>) -> Result<String, String> {
        self.joined.borrow_mut().push(rustix::fs::fstat(namespace).map_err(|error| error.to_string())?.st_ino);
        if let Some(name) = name.filter(|_| !self.lost) {
            name.clone_into(&mut self.uts.borrow_mut());
        }
        Ok(self.uts.borrow().clone())
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        if let [program, query, path] = argv {
            if let Some(path) = path.strip_prefix("local:") {
                return self.run(0, &[program.clone(), query.clone(), path.to_owned()]);
            }
        }
        self.exec(0, argv, None).and_then(|answer| {
            if answer.code == Some(0) {
                String::from_utf8(answer.stdout).map_err(|error| error.to_string())
            } else {
                Err("guest command failed".to_owned())
            }
        })
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        let command = self.command.ok_or_else(|| format!("no incus exec call may run: {argv:?}"))?;
        self.calls.borrow_mut().push(argv.to_vec());
        command(self, argv)
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

#[test]
fn guarded_guest_file_replaces_and_deletes_only_the_admitted_revision() {
    let guest = Box::new();
    let path = guest.guest("/etc/live.conf");
    std::fs::write(&path, "original").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    guest.write("/candidate", b"desired");
    let revision = |bytes| json!({"sha256": crate::sha256(bytes), "uid": 0, "gid": 0, "mode": "0644"});
    let mut write = json!({
        "state": "file", "at": at(), "path": "/etc/live.conf", "content": {"node_file": "/candidate"},
        "owner": {"uid": 0, "gid": 0, "mode": "0644"}, "from_revision": revision(b"foreign"),
    });
    assert_eq!(crate::file_ensure(&guest, &write).unwrap_err().code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&path).unwrap(), b"original");
    write["from_revision"] = revision(b"original");
    assert_eq!(crate::file_ensure(&guest, &write), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &write), Ok(0));
    let mut delete = json!({"state": "absent", "at": at(), "path": "/etc/live.conf", "from_revision": revision(b"original")});
    assert_eq!(crate::file_ensure(&guest, &delete).unwrap_err().code, "owned_revision_conflict");
    delete["from_revision"] = revision(b"desired");
    assert_eq!(crate::file_ensure(&guest, &delete), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &delete), Ok(0));
    let fields = write.as_object_mut().unwrap();
    fields.remove("from_revision");
    fields.insert("expect_absent".to_owned(), true.into());
    std::os::unix::fs::symlink("/candidate", &path).unwrap();
    assert_eq!(crate::file_ensure(&guest, &write).unwrap_err().code, "owned_revision_conflict");
    std::fs::remove_file(&path).unwrap();
    assert_eq!(crate::file_ensure(&guest, &write), Ok(1));
    assert_eq!(crate::file_ensure(&guest, &write), Ok(0));
}

#[test]
fn guest_service_file_prefix_reports_only_metadata() {
    let guest = Box::new();
    let path = guest.guest("/etc/live.conf");
    let bytes = b"# Marker\nkey=private-value\n";
    std::fs::write(&path, bytes).unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    let answer = file_read(&guest, &json!({"at": at(), "path": "/etc/live.conf", "prefix": "# Marker\n"})).unwrap();
    let answer = serde_json::to_value(answer).unwrap();
    assert_eq!(answer["prefix_matches"], true);
    assert_eq!(answer["sha256"], crate::sha256(bytes));
    assert!(!answer.to_string().contains("private-value"));
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("/other", path).unwrap();
    let answer = file_read(&guest, &json!({"at": at(), "path": "/etc/live.conf", "prefix": "# Marker\n"})).unwrap();
    let answer = serde_json::to_value(answer).unwrap();
    assert_eq!(answer["type"], "symlink");
    assert_eq!(answer["prefix_matches"], false);
    assert!(answer["sha256"].is_null());
}

fn fifo(path: &Path) {
    rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0).expect("a FIFO");
}

/// Every check the container must pass, each failing before any action: neither the file nor the kernel name changes.
#[test]
fn a_container_that_is_not_local_running_and_verified_is_refused_before_any_action() {
    // What a refused order must leave alone: the container's `/etc/hostname` and the kernel name in its UTS namespace.
    let changed = |made: &Box| made.guest("/etc/hostname").symlink_metadata().is_ok() || *made.uts.borrow() != "old";
    // A clustered server: the instance's location must be this server's own name.
    for (location, outcome) in [("beast", Ok(2)), ("other", Err("hostname.ensure_failed")), ("", Err("hostname.ensure_failed"))] {
        let mut made = Box::new();
        made.clustered = true;
        made.location = location;
        assert_eq!(hostname(&made, "copy-1"), outcome, "{location}");
        assert_eq!(changed(&made), outcome.is_ok(), "{location}");
    }
    // A virtual machine, an instance that does not run, and a pid in another instance's payload cgroup, in a cgroup whose
    // name only starts with the payload's, or in the Node's own.
    let mut vm = Box::new();
    vm.kind = "virtual-machine";
    assert_eq!(hostname(&vm, "copy-1"), Err("hostname.ensure_failed"));
    assert_eq!(vm.queries(), 1, "only the instance query");
    let mut stopped = Box::new();
    stopped.status = "Stopped";
    assert_eq!(hostname(&stopped, "copy-1"), Err("hostname.ensure_failed"));
    assert!(!changed(&stopped));
    for cgroup in ["0::/lxc.payload.copies_other/init.scope\n", "0::/lxc.payload.copies_copy-10/init.scope\n", "0::/system.slice/sshd.service\n", "0::/lxc.payload.copy-1/init.scope\n", ""] {
        let made = Box::new();
        made.write("/proc/4242/cgroup", cgroup.as_bytes());
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"), "{cgroup}");
        assert!(!changed(&made), "{cgroup}");
    }
    // An init that shares the executor's mount or UTS namespace.
    for kind in ["mnt", "uts"] {
        let made = Box::new();
        std::fs::remove_file(made.path(&format!("/proc/4242/ns/{kind}"))).expect("rm");
        std::fs::hard_link(made.path(&format!("/proc/self/ns/{kind}")), made.path(&format!("/proc/4242/ns/{kind}"))).expect("the same namespace");
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"), "{kind}");
        assert!(!changed(&made), "{kind}");
    }
    // An init that changed during the call fails it.
    let made = Box::new();
    *made.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
}

#[test]
fn the_payload_cgroup_is_project_qualified_outside_the_default_project() {
    let made = Box::new();
    made.write("/proc/4242/cgroup", b"0::/lxc.payload.copy-1/init.scope\n");
    let order = json!({"hostname": "copy-1", "at": {"instance": {"project": "default", "name": "copy-1"}}});
    // The fake answers only the `copies` project, so the call fails on its query; the cgroup rule itself is checked here.
    assert_eq!(hostname_ensure(&made, &order).map_err(|failure| failure.code), Err("hostname.ensure_failed"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copy-1/init.scope\n", "lxc.payload.copy-1"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copies_copy-1\n", "lxc.payload.copies_copy-1"));
    assert!(!crate::guest::payload_cgroup(b"0::/lxc.monitor.copy-1\n", "lxc.payload.copy-1"));
    assert!(!crate::guest::payload_cgroup(b"1:name=systemd:/lxc.payload.copy-1\n", "lxc.payload.copy-1"));
}

#[test]
fn file_read_sealed_at_reads_only_a_plain_file_through_the_verified_parent() {
    let made = Box::new();
    let key = super::row2_tests::recipient();
    let sealed = |path: &str| json!({"path": path, "at": at(), "content": {"offset": 0, "length": 32768}, "seal_to": key});
    let read = |path: &str| file_read(&made, &sealed(path)).map(|read| serde_json::to_string(&read).expect("JSON")).map_err(|failure| (failure.code, failure.detail));
    let secret = "DB_PASSWORD=marker-7f3a\n";
    std::fs::write(made.guest("/srv/.env"), secret).expect("the file");
    let answer = read("/srv/.env").expect("sealed");
    assert!(answer.contains("\"sealed\":") && !answer.contains("marker-7f3a") && !answer.contains("base64"), "{answer}");
    let opened = super::row2_tests::open(&answer);
    assert_eq!(opened, secret.as_bytes());
    assert_eq!(read("/srv/missing"), Ok(json!({"state": "absent"}).to_string()));
    // A link at the path, to a file inside or out, a folder, a FIFO and a file past 1 MiB are refused, quoting nothing.
    std::os::unix::fs::symlink("/srv/.env", made.guest("/srv/linked")).expect("a link");
    std::fs::create_dir(made.guest("/srv/dir")).expect("a folder");
    fifo(&made.guest("/srv/fifo"));
    std::fs::write(made.guest("/srv/large"), vec![b'x'; 1024 * 1024 + 1]).expect("large");
    for path in ["/srv/linked", "/srv/dir", "/srv/fifo", "/srv/large"] {
        let (code, detail) = read(path).expect_err(path);
        assert_eq!((code, detail.as_str()), ("file.read_failed", "the sealed read failed at the guest read"), "{path}");
    }
    // A link on the way is never followed.
    std::os::unix::fs::symlink("/srv", made.guest("/run/up")).expect("a link");
    assert_eq!(read("/run/up/.env").map_err(|(code, _)| code), Err("file.read_failed"));
    // Exactly 1 MiB is read.
    std::fs::write(made.guest("/srv/edge"), vec![b'x'; 1024 * 1024]).expect("edge");
    assert!(read("/srv/edge").is_ok());
}

#[test]
fn file_read_sealed_at_never_opens_a_fifo_for_reading() {
    // A FIFO with no writer would block an open for reading: the read answers at once because only its `O_PATH` is opened.
    let made = Box::new();
    fifo(&made.guest("/srv/.env"));
    let key = super::row2_tests::recipient();
    let started = std::time::Instant::now();
    let read = file_read(&made, &json!({"path": "/srv/.env", "at": at(), "content": {"offset": 0, "length": 8}, "seal_to": key}));
    assert_eq!(read.map_err(|failure| failure.code).err(), Some("file.read_failed"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn file_read_filesystem_at_crosses_no_link_and_reads_the_entry_itself() {
    let made = Box::new();
    let read = |path: &str| file_read(&made, &json!({"path": path, "filesystem": true, "at": at()})).map(|read| serde_json::to_value(read).expect("JSON")).map_err(|failure| failure.code);
    assert!(read("/run/key").expect("present")["filesystem"].is_string());
    assert_eq!(read("/run/missing"), Ok(json!({"state": "absent"})));
    std::os::unix::fs::symlink("/run/key", made.guest("/run/link")).expect("a link");
    assert_eq!(read("/run/link"), Ok(json!({"state": "present", "type": "symlink"})));
    assert_eq!(read("/run/link/x"), Err("file.read_failed"));
}

fn hostname(made: &Box, name: &str) -> Result<u32, &'static str> {
    hostname_ensure(made, &json!({"hostname": name, "at": at()})).map_err(|failure| failure.code)
}

#[test]
fn hostname_at_writes_a_fresh_entry_renamed_over_etc_hostname_and_leaves_other_links_of_the_old_file() {
    let made = Box::new();
    let file = made.guest("/etc/hostname");
    std::fs::write(&file, b"old\n").expect("the file");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).expect("mode");
    std::fs::hard_link(&file, made.guest("/srv/other-name")).expect("a hard link");
    assert_eq!(hostname(&made, "copy-1"), Ok(2));
    assert_eq!(std::fs::read(&file).expect("new"), b"copy-1\n");
    assert_eq!(std::fs::metadata(&file).expect("meta").mode() & 0o7777, 0o640, "the mode is kept");
    assert_eq!(std::fs::read(made.guest("/srv/other-name")).expect("other"), b"old\n", "another hard link is never written");
    assert_eq!(*made.uts.borrow(), "copy-1");
    let theirs = std::fs::metadata(made.path("/proc/4242/ns/uts")).expect("the init's namespace").ino();
    assert!(made.joined.borrow().iter().all(|ino| *ino == theirs), "only through the init's pinned namespace");
    // Converged: nothing changes.
    assert_eq!(hostname(&made, "copy-1"), Ok(0));
    // A missing file is made with the owner of `/etc` and 0644; nothing is left under a temporary name.
    std::fs::remove_file(&file).expect("rm");
    assert_eq!(hostname(&made, "copy-1"), Ok(1));
    let meta = std::fs::metadata(&file).expect("made");
    let etc = std::fs::metadata(made.guest("/etc")).expect("etc");
    assert_eq!((meta.uid(), meta.gid(), meta.mode() & 0o7777), (etc.uid(), etc.gid(), 0o644));
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc")).expect("etc").filter_map(Result::ok).map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| name.starts_with('.')).collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn hostname_at_refuses_a_link_a_folder_a_fifo_or_a_large_file_at_etc_hostname_before_any_change() {
    let made = Box::new();
    let file = made.guest("/etc/hostname");
    std::fs::write(made.guest("/srv/target"), b"kept\n").expect("target");
    for setup in ["link", "folder", "fifo", "large"] {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&file);
        match setup {
            "link" => std::os::unix::fs::symlink("/srv/target", &file).expect("a link"),
            "folder" => std::fs::create_dir(&file).expect("a folder"),
            "fifo" => fifo(&file),
            _ => std::fs::write(&file, vec![b'a'; 257]).expect("large"),
        }
        assert_eq!(hostname(&made, "copy-1"), Err("hostname.state_ambiguous"), "{setup}");
        assert_eq!(*made.uts.borrow(), "old", "{setup}: the kernel name is unchanged");
    }
    assert_eq!(std::fs::read(made.guest("/srv/target")).expect("kept"), b"kept\n");
}

#[test]
fn hostname_at_refuses_an_etc_reached_through_a_link_and_fails_a_lost_kernel_name_or_a_changed_init() {
    let made = Box::new();
    std::fs::create_dir_all(made.guest("/srv/etc")).expect("elsewhere");
    std::fs::rename(made.guest("/etc"), made.guest("/srv/real-etc")).expect("move");
    std::os::unix::fs::symlink("srv/etc", made.guest("/etc")).expect("a link");
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
    assert!(made.guest("/srv/etc/hostname").symlink_metadata().is_err());
    assert_eq!(*made.uts.borrow(), "old");
    let mut lost = Box::new();
    lost.lost = true;
    assert_eq!(hostname(&lost, "copy-1"), Err("hostname.not_converged"));
    let changed = Box::new();
    *changed.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&changed, "copy-1"), Err("hostname.ensure_failed"));
}

/// Neither the file nor the kernel name changed: no write ran.
fn unwritten(made: &Box) {
    assert!(made.guest("/etc/hostname").symlink_metadata().is_err(), "/etc/hostname is not written");
    assert_eq!(*made.uts.borrow(), "old", "the kernel name is not set");
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc")).expect("etc").filter_map(Result::ok).map(|entry| entry.file_name()).collect();
    assert!(left.is_empty(), "nothing is staged: {left:?}");
}

/// The init's pid that changed between the verification and the first write, or a pinned process that left the payload
/// cgroup, is refused before any write: the check runs before each write, through the pinned `/proc` folder.
#[test]
fn hostname_at_refuses_a_changed_pid_or_a_left_cgroup_before_any_write() {
    // The first state query verifies the init; the second, before the first write, names another pid.
    let changed = Box::new();
    *changed.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(hostname(&changed, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&changed);
    assert_eq!(changed.states.get(), 2, "refused at the check before the first write");
    // The same pid, but the process the pinned folder names is no longer in the payload cgroup.
    let moved = Box::new();
    moved.hook.set(Some((2, |made: &Box| made.write("/proc/4242/cgroup", b"0::/system.slice/sshd.service\n"))));
    assert_eq!(hostname(&moved, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&moved);
}

/// A pinned UTS namespace that is the executor's own is refused before any `setns`: at the verification, before each write,
/// and in the production thread itself.
#[test]
fn hostname_at_refuses_the_executor_s_own_uts_namespace_and_leaves_the_host_name() {
    // The executor's namespace becomes the one the pinned descriptor names after the verification, before the first write.
    let made = Box::new();
    made.hook.set(Some((2, |made: &Box| {
        std::fs::remove_file(made.path("/proc/self/ns/uts")).expect("rm");
        std::fs::hard_link(made.path("/proc/4242/ns/uts"), made.path("/proc/self/ns/uts")).expect("the same namespace");
    })));
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.ensure_failed"));
    unwritten(&made);
    // The production `setns` thread refuses the executor's own namespace before it joins it: the Node's name is unchanged.
    let before = rustix::system::uname().nodename().to_owned();
    let own = std::fs::File::open("/proc/self/ns/uts").expect("the executor's own namespace");
    let refused = System::uts_hostname(&crate::NodeSystem::new("/nonexistent"), std::os::fd::AsFd::as_fd(&own), Some("renamed-node"));
    assert_eq!(refused, Err("the UTS namespace is the executor's own".to_owned()));
    assert_eq!(rustix::system::uname().nodename().to_owned(), before);
}

/// The staged entry is created exclusively: a name that is there, another hard link of a file or a link, fails and the file
/// it names is never written.
#[test]
fn a_staged_entry_never_reuses_a_name_that_is_there() {
    let made = Box::new();
    std::fs::write(made.guest("/srv/victim"), b"kept").expect("victim");
    std::fs::hard_link(made.guest("/srv/victim"), made.guest("/etc/.hostname.staged")).expect("a hard link");
    std::os::unix::fs::symlink("/srv/victim", made.guest("/etc/.hostname.linked")).expect("a link");
    let etc = rustix::fs::open(made.guest("/etc"), rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY, rustix::fs::Mode::empty()).expect("etc");
    let (uid, gid) = (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw());
    for name in [".hostname.staged", ".hostname.linked"] {
        assert!(crate::guest::stage(&made, &etc, name, b"evil\n", crate::Ids { uid, gid, mode: 0o644 }, None).is_err(), "{name}");
    }
    assert_eq!(std::fs::read(made.guest("/srv/victim")).expect("kept"), b"kept");
    assert!(crate::guest::stage(&made, &etc, ".hostname.fresh", b"new\n", crate::Ids { uid, gid, mode: 0o600 }, None).is_ok());
    assert_eq!(std::fs::metadata(made.guest("/etc/.hostname.fresh")).expect("fresh").mode() & 0o7777, 0o600);
}

/// Runs [`leaf_mounts_in_a_namespace`] in a new mount namespace, as `acl_hard_links` does: a user namespace first, else root
/// through `sudo -n`. A host with neither fails: the mount proof is never skipped.
#[test]
fn a_regular_file_bind_mounted_at_the_leaf_is_refused_by_the_sealed_read_and_the_hostname() {
    use std::fmt::Write as _;
    let test = std::env::current_exe().expect("the test binary");
    let inner = ["--exact", "guest_tests::leaf_mounts_in_a_namespace", "--ignored", "--nocapture", "--test-threads=1"];
    let mut tried = String::new();
    for launcher in [&["unshare", "--user", "--map-root-user", "--mount", "--"][..], &["sudo", "-n", "unshare", "--mount", "--propagation", "private", "--"][..]] {
        let held = std::process::Command::new(launcher[0]).args(&launcher[1..]).arg(&test).args(inner).output().expect("a launcher");
        let (out, err) = (String::from_utf8_lossy(&held.stdout), String::from_utf8_lossy(&held.stderr));
        if out.contains("bind mounts made") {
            assert!(held.status.success() && out.contains("1 passed"), "{launcher:?}: {out}{err}");
            return;
        }
        let _ = writeln!(tried, "{launcher:?}: {out}{err}");
    }
    panic!("no launcher could make the bind mounts:\n{tried}");
}

/// A regular file outside the container bind-mounted at `/srv/.env` and at `/etc/hostname`: neither is opened, read or
/// replaced.
#[test]
#[ignore = "runs inside the namespace that a_regular_file_bind_mounted_at_the_leaf_is_refused_by_the_sealed_read_and_the_hostname makes"]
fn leaf_mounts_in_a_namespace() {
    let made = Box::new();
    made.write("/outside", b"DB_PASSWORD=outside-marker\n");
    std::fs::write(made.guest("/srv/.env"), b"inner\n").expect("the leaf");
    std::fs::write(made.guest("/etc/hostname"), b"old\n").expect("the leaf");
    for point in ["/srv/.env", "/etc/hostname"] {
        assert!(std::process::Command::new("mount").arg("--bind").arg(made.path("/outside")).arg(made.guest(point)).status().expect("mount").success(), "{point}");
    }
    println!("bind mounts made");
    let key = super::row2_tests::recipient();
    let read = file_read(&made, &json!({"path": "/srv/.env", "at": at(), "content": {"offset": 0, "length": 64}, "seal_to": key}));
    assert_eq!(read.map_err(|failure| failure.code).err(), Some("file.read_failed"));
    assert_eq!(hostname(&made, "copy-1"), Err("hostname.state_ambiguous"));
    assert_eq!(*made.uts.borrow(), "old", "the kernel name is unchanged");
    assert_eq!(std::fs::read(made.path("/outside")).expect("outside"), b"DB_PASSWORD=outside-marker\n");
    for point in ["/srv/.env", "/etc/hostname"] {
        assert!(std::process::Command::new("umount").arg(made.guest(point)).status().expect("umount").success(), "{point}");
    }
}

#[test]
fn guarded_guest_restart_requires_the_active_invocation_and_recovers_without_restarting_twice() {
    fn systemctl(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        let stdout = if argv.iter().any(|arg| arg == "--property=ControlGroup") {
            "/system.slice/test.service\n".to_owned()
        } else if argv.ends_with(&strings(&["/usr/bin/cat", "--",
            "/sys/fs/cgroup/system.slice/test.service/cgroup.stat",
            "/sys/fs/cgroup/system.slice/test.service/cgroup.procs"])) {
            "nr_descendants 0\nnr_dying_descendants 0\n4\n5\n".to_owned()
        } else if argv.iter().any(|arg| arg == "show") {
            format!("LoadState=loaded\nActiveState=active\nInvocationID={:032x}\nActiveEnterTimestampMonotonic=50\nMainPID=4\n", guest.invocation.get())
        } else if argv.ends_with(&strings(&["/usr/bin/systemctl", "try-restart", "--no-block", "--", "test.service"])) {
            guest.invocation.set(guest.invocation.get() + 1);
            String::new()
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(systemctl);
    let note = RefCell::new(None);
    let store = |value: &Value| {
        note.replace(Some(value.clone()));
        Ok(())
    };
    let mut input = json!({"at": at(), "unit": "test.service", "expect_invocation": format!("{:032x}", 2), "budget_ms": 5000});
    assert_eq!(crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store).err().map(|error| error.code), Some("unit.invocation_changed"));
    assert!(note.borrow().is_none());

    input["expect_invocation"] = json!(format!("{:032x}", 1));
    let before_commit = |_record: &Value| {
        guest.invocation.set(2);
        Ok(())
    };
    assert_eq!(crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &before_commit).err().map(|error| error.code), Some("unit.invocation_changed"));

    guest.invocation.set(1);
    input["expect_members"] = json!([4]);
    let busy = crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store);
    assert_eq!(busy.err().map(|error| error.code), Some("unit.members_changed"));
    assert_eq!(guest.invocation.get(), 1);
    input["expect_members"] = json!([4, 5]);
    let result = crate::unit_restart(&guest, &input, crate::Attempt::Fresh, &store).expect("restart");
    assert_eq!(serde_json::from_str::<Value>(&result).expect("JSON")["state"], "restarted");
    let result = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &|_| Err("no new note".to_owned())).expect("recover");
    assert_eq!(serde_json::from_str::<Value>(&result).expect("JSON")["state"], "recovered");
    assert_eq!(guest.invocation.get(), 2);

    let replaced = format!("4242 (init) S{} 98766\n", " 0".repeat(18));
    guest.write("/proc/4242/stat", replaced.as_bytes());
    let reused_pid = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &store);
    assert_eq!(reused_pid.err().map(|error| error.code), Some("unit.restart_unresolved"));

    std::fs::create_dir(guest.path("/proc/5151/root")).expect("replacement guest root");
    *guest.pids.borrow_mut() = vec![5151];
    let outcome = crate::unit_restart(&guest, &input, crate::Attempt::Recovered(note.borrow().as_ref()), &store);
    assert_eq!(outcome.err().map(|error| error.code), Some("unit.restart_unresolved"));
}

#[test]
fn guest_process_facts_are_bound_to_the_same_active_invocation() {
    fn systemctl(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        let stdout = if argv.iter().any(|arg| arg == "--property=ControlGroup") {
            "/system.slice/test.service\n".to_owned()
        } else if argv.iter().any(|arg| arg == "/usr/bin/cat") {
            "nr_descendants 0\nnr_dying_descendants 0\n4\n5\n".to_owned()
        } else if argv.ends_with(&strings(&["/usr/bin/ps", "ww", "-o", "pid=,ppid=,sid=,tty=,comm=", "-p", "4,5"])) {
            if guest.invocation.get() == 2 {
                guest.invocation.set(3);
            }
            "4 1 4 ? server\n5 4 5 pts/0 worker\n".to_owned()
        } else if argv.iter().any(|arg| arg == "show") {
            format!("LoadState=loaded\nActiveState=active\nInvocationID={:032x}\nMainPID=4\n", guest.invocation.get())
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(systemctl);
    let mut input = json!({"unit": "test.service", "processes": true, "budget_ms": 5000});
    assert_eq!(crate::unit_read(&guest, &input).unwrap_err().code, "host.input_invalid");
    input["at"] = at();
    let result: Value = serde_json::from_str(&crate::unit_read(&guest, &input).expect("facts")).expect("JSON");
    assert_eq!(result, json!({"invocation_id": format!("{:032x}", 1), "main_pid": 4, "processes": [
        {"pid":4,"ppid":1,"sid":4,"tty":"?","comm":"server"},
        {"pid":5,"ppid":4,"sid":5,"tty":"pts/0","comm":"worker"}
    ]}));
    guest.invocation.set(2);
    assert_eq!(crate::unit_read(&guest, &input).unwrap_err().code, "unit.members_unreadable");
}

#[test]
fn guest_file_stat_reports_exact_change_time_and_lstat_size() {
    let guest = Box::new();
    guest.write("/proc/4242/root/srv/source", b"fixture");
    let source = guest.guest("/srv/source");
    let link = guest.guest("/srv/link");
    std::os::unix::fs::symlink("source", &link).expect("a link");
    let mut input = json!({"at": at(), "revision": true, "path": "/srv/source"});
    let read = |input: &Value| serde_json::to_value(crate::file_stat(&guest, input).expect("stat")).expect("json");
    for (name, path, kind) in [
        ("/srv/source", source, "file"),
        ("/srv/link", link, "symlink"),
        ("/srv", guest.guest("/srv"), "directory"),
    ] {
        input["path"] = json!(name);
        let expected = path.symlink_metadata().expect("metadata");
        assert_eq!(read(&input), json!({
            "status": "revision", "kind": kind, "ctime_unix_seconds": expected.ctime(),
            "ctime_nanoseconds": expected.ctime_nsec(), "size": expected.len(),
        }));
    }

    input["path"] = json!("/srv/missing");
    assert_eq!(read(&input), json!({"status": "absent"}));
    input["path"] = json!("/srv/missing/source");
    assert_eq!(crate::file_stat(&guest, &input).unwrap_err().code, "file.stat_failed");
}

#[test]
fn guest_metadata_changes_only_the_observed_inode_and_preserves_its_content() {
    let guest = Box::new();
    guest.write("/proc/4242/root/srv/source", b"fixture");
    let path = guest.guest("/srv/source");
    let before = path.metadata().unwrap();
    guest.write("/proc/4242/uid_map", format!("2750 {} 2\n", before.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("33 {} 1\n", before.gid()).as_bytes());
    let read = |path| {
        let input = json!({"at": at(), "revision": true, "metadata": true, "path": path});
        json!(crate::file_stat(&guest, &input).unwrap())["metadata"].clone()
    };
    let original = read("/srv/source");
    assert_eq!(original["uid"], 2750);
    assert_eq!(original["gid"], 33);
    assert_eq!(original["revision"]["inode"], before.ino());
    let mut order = json!({"at": at(), "state": "metadata", "path": "/srv/source", "mode": "0610",
        "from_revision": original["revision"]});
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), b"fixture");
    assert_eq!(path.metadata().unwrap().ino(), before.ino());
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");

    let updated = read("/srv/source");
    assert_eq!(updated["mode"], "0610");
    order["from_revision"] = updated["revision"].clone();
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 0);

    std::fs::hard_link(&path, guest.guest("/srv/hard")).unwrap();
    let linked = read("/srv/source");
    assert_eq!(linked["links"], 2);
    order["from_revision"] = linked["revision"].clone();
    order["uid"] = json!(2751);
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");

    std::os::unix::fs::symlink("source", guest.guest("/srv/link")).unwrap();
    let link = read("/srv/link");
    order["from_revision"] = link["revision"].clone();
    order["path"] = json!("/srv/link");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "host.input_invalid");
    assert_eq!(read("/srv/source")["mode"], "0610");

    let _socket = std::os::unix::net::UnixListener::bind(guest.guest("/srv/socket")).unwrap();
    order["path"] = json!("/srv/socket");
    order["from_revision"] = read("/srv/socket")["revision"].clone();
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "host.input_invalid");

    order["path"] = json!("/srv/source");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");
}

#[test]
fn guest_line_prefix_reports_presence_without_returning_any_file_bytes() {
    let guest = Box::new();
    guest.write("/proc/4242/root/srv/environment", b"OTHER=fixture-value\n VP_NODE_VERSION=ignored");
    let mut order = json!({"at": at(), "path":"/srv/environment", "line_prefix":"VP_NODE_VERSION="});
    let read = |order: &Value| crate::file_read(&guest, order).map(|answer| json!(answer));
    assert_eq!(read(&order).unwrap(), json!({"state":"line_prefix","found":false}));
    guest.write("/proc/4242/root/srv/environment", b"OTHER=fixture-value\rVP_NODE_VERSION=24.22.1");
    assert_eq!(read(&order).unwrap(), json!({"state":"line_prefix","found":true}));
    std::os::unix::fs::symlink("environment", guest.guest("/srv/link")).unwrap();
    order["path"] = json!("/srv/link");
    assert_eq!(read(&order).unwrap_err().code, "file.read_failed");
    order["path"] = json!("/srv/missing");
    assert_eq!(read(&order).unwrap(), json!({"state":"absent"}));
    order["content"] = json!({"offset":0,"length":10});
    assert_eq!(read(&order).unwrap_err().code, "host.input_invalid");
}

#[test]
fn guest_directory_publish_exchanges_only_the_observed_sibling_symlink() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert!(argv.windows(8).any(|fields| fields == strings(&[
            "/usr/bin/setpriv", "--reuid", "1000", "--regid", "1001", "--init-groups", "--", "/usr/bin/mv",
        ])));
        let move_at = argv.iter().position(|part| part == "/usr/bin/mv").unwrap();
        let arguments = &argv[move_at + 1..];
        assert_eq!(&arguments[1..4], strings(&["--no-copy", "--no-target-directory", "--"]));
        let output = std::process::Command::new("/usr/bin/mv")
            .args(&arguments[..4])
            .args(arguments[4..].iter().map(|path| guest.guest(path)))
            .output().unwrap();
        Ok(Exit { code: output.status.code(), stdout: output.stdout, stderr: output.stderr })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    guest.write("/proc/4242/root/srv/source/marker", b"private");
    guest.write("/proc/4242/root/shared/marker", b"shared");
    let folder = guest.guest("/srv").metadata().unwrap();
    guest.write("/proc/4242/uid_map", format!("1000 {} 1\n", folder.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("1001 {} 1\n", folder.gid()).as_bytes());
    let live = guest.guest("/srv/live");
    std::os::unix::fs::symlink("../shared", &live).unwrap();
    let revision = |path| {
        let input = json!({"at": at(), "revision": true, "metadata": true, "path": path});
        json!(crate::file_stat(&guest, &input).unwrap())["metadata"]["revision"].clone()
    };
    let source = revision("/srv/source");
    let old = revision("/srv/live");
    let mut order = json!({"at": at(), "state":"publish_directory", "publication":{
        "path":"/srv/live","staged":"/srv/source","from_revision":source,"replacing":source,"uid":1000,"gid":1001
    }});
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");
    assert_eq!(std::fs::read(live.join("marker")).unwrap(), b"shared");
    order["publication"]["replacing"] = old;
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 1);
    assert_eq!(std::fs::read(live.join("marker")).unwrap(), b"private");
    assert_eq!(std::fs::read(guest.guest("/shared/marker")).unwrap(), b"shared");
    assert_eq!(std::fs::read_link(guest.guest("/srv/source")).unwrap(), Path::new("../shared"));
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 0);

    order["publication"] = json!({"path":"/srv/new","staged":"/srv/live","from_revision":revision("/srv/live"),"uid":1000,"gid":1001});
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 1);
    assert!(!live.exists());
    assert_eq!(std::fs::read(guest.guest("/srv/new/marker")).unwrap(), b"private");
}

#[test]
fn guest_directory_copy_uses_an_absent_staging_name_and_the_admitted_account() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert_eq!(argv.get(5).map(String::as_str), Some("local:copy-1"));
        assert!(argv.ends_with(&strings(&[
            "/usr/bin/setpriv", "--reuid", "1000", "--regid", "1001", "--init-groups", "--",
            "/usr/bin/cp", "--archive", "--no-preserve=ownership", "--update=none-fail",
            "--no-target-directory", "--", "/shared/version", "/srv/stage",
        ])));
        guest.write("/proc/4242/root/srv/stage/bin/node", b"fixture");
        Ok(Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    guest.write("/proc/4242/root/shared/version/bin/node", b"fixture");
    let folder = guest.guest("/srv").metadata().unwrap();
    guest.write("/proc/4242/uid_map", format!("1000 {} 1\n", folder.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("1001 {} 1\n", folder.gid()).as_bytes());
    let mut order = json!({"at": at(), "state":"copy_directory", "copy":{
        "source":"/shared/version","path":"/srv/stage","uid":1000,"gid":1001
    }});
    assert_eq!(crate::file_ensure(&guest, &order).unwrap(), 1);
    assert_eq!(std::fs::read(guest.guest("/srv/stage/bin/node")).unwrap(), b"fixture");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");
    std::os::unix::fs::symlink("version", guest.guest("/shared/link")).unwrap();
    order["copy"]["source"] = json!("/shared/link");
    order["copy"]["path"] = json!("/srv/new");
    assert_eq!(crate::file_ensure(&guest, &order).unwrap_err().code, "owned_revision_conflict");
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/cp")).count(), 1);
}

#[test]
fn guest_file_move_uses_the_admitted_account_and_verifies_publication() {
    fn move_file(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert_eq!(
            argv.get(4..10),
            Some(strings(&["--user", "1000", "--group", "1001", "--cwd", "/"]).as_slice())
        );
        assert_eq!(argv.get(11).map(String::as_str), Some("local:copy-1"));
        assert!(argv.ends_with(&strings(&["/usr/bin/mv", "--no-copy", "-T", "--", "/srv/pending", "/srv/current"])));
        std::fs::rename(guest.guest("/srv/pending"), guest.guest("/srv/current"))
            .map_err(|error| error.to_string())?;
        Ok(Exit { code: Some(0), stdout: Vec::new(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(move_file);
    guest.write("/proc/4242/root/srv/pending", b"v2");
    guest.write("/proc/4242/root/srv/current", b"v1");
    let info = guest.guest("/srv/pending").metadata().expect("metadata");
    guest.write("/proc/4242/uid_map", format!("1000 {} 1\n", info.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("1001 {} 1\n", info.gid()).as_bytes());
    let mut input = json!({"at": at(), "state": "move", "path": "/srv/current", "staged": "/srv/pending",
        "sha256": crate::sha256(b"v2"), "uid": 1000, "gid": 1001});

    input["sha256"] = json!(crate::sha256(b"wrong"));
    assert_eq!(crate::file_ensure(&guest, &input).unwrap_err().code, "file.guest_move_failed");
    assert_eq!(std::fs::read(guest.guest("/srv/current")).expect("old live"), b"v1");

    input["sha256"] = json!(crate::sha256(b"v2"));
    assert_eq!(crate::file_ensure(&guest, &input).expect("publish"), 1);
    assert_eq!(std::fs::read(guest.guest("/srv/current")).expect("new live"), b"v2");
    assert!(!guest.guest("/srv/pending").exists());
    assert_eq!(crate::file_ensure(&guest, &input).expect("replay"), 0);
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/mv")).count(), 1);
}

#[test]
fn guest_session_uses_the_admitted_account_and_returns_only_a_sealed_token() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use crypto_box::SecretKey;

    const TOKEN: &str = "disposable-session-token";
    fn conn(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        if argv.get(4..10) != Some(strings(&["--user", "1000", "--group", "1001", "--cwd", "/"]).as_slice()) ||
            argv.get(11).map(String::as_str) != Some("local:copy-1") ||
            !argv.ends_with(&strings(&["--base-dir", "/home/test"])) {
            return Err("wrong execution account or state home".to_owned());
        }
        let stdout = if argv.iter().any(|arg| arg == "list") {
            if guest.invocation.get() == 2 { json!([{"subject": "request-1"}]) } else { json!([]) }
        } else if argv.iter().any(|arg| arg == "issue") {
            let subject = if guest.invocation.get() == 3 { "different-request" } else { "request-1" };
            guest.invocation.set(2);
            json!({"sessionId": "9d77ff10-6606-44f4-b5c3-927934dc8301", "token": TOKEN, "scopes": ["access:read"], "expiresAt": "2026-12-02T15:12:05.038Z", "subject": subject})
        } else {
            return Err("unexpected guest command".to_owned());
        };
        Ok(Exit { code: Some(0), stdout: stdout.to_string().into_bytes(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(conn);
    let binary = guest.guest("/opt/conn-server");
    std::fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary directory");
    std::fs::write(&binary, b"fixture").expect("binary");
    for path in [&binary, binary.parent().expect("binary parent")] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("trusted permissions");
    }
    let meta = binary.metadata().expect("metadata");
    guest.write("/proc/4242/uid_map", format!("0 {} 1\n", meta.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("0 {} 1\n", meta.gid()).as_bytes());
    guest.write("/proc/4242/root/home/test/userdata/environment-id", b"fixture-env\n");
    let key = SecretKey::from([9; 32]);
    let input = json!({"at": at(), "binary": "/opt/conn-server", "home": "/home/test", "uid": 1000, "gid": 1001, "environment_id": "fixture-env",
        "session": {"label": "test", "subject": "request-1", "scopes": ["access:read"], "ttl": "30d",
            "seal_to": STANDARD.encode(key.public_key().as_bytes())}});
    let session = crate::guest_session_issue(&guest, &input).expect("issue");
    assert_eq!(session.session_id, "9d77ff10-6606-44f4-b5c3-927934dc8301");
    assert!(!serde_json::to_string(&session).expect("receipt").contains(TOKEN));
    let opening = key.unseal(&STANDARD.decode(session.sealed).expect("base64")).expect("decrypt");
    assert_eq!(serde_json::from_slice::<Value>(&opening).expect("JSON"), json!({"token": TOKEN, "expires_at": "2026-12-02T15:12:05.038Z"}));
    let second = crate::guest_session_issue(&guest, &input);
    assert_eq!(second.err().map(|error| error.code), Some("conn.session_issued"));

    let wrong = { let mut input = input.clone(); input["environment_id"] = json!("another-env"); input };
    let failed = crate::guest_session_issue(&guest, &wrong);
    assert_eq!(failed.err().map(|error| error.code), Some("conn.environment_changed"));

    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o666)).expect("make untrusted");
    let bad = crate::guest_session_issue(&guest, &input);
    assert_eq!(bad.err().map(|error| error.code), Some("conn.binary_untrusted"));
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "issue")).count(), 1);

    std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).expect("restore trusted permissions");
    guest.invocation.set(3);
    let wrong_subject = crate::guest_session_issue(&guest, &input).expect_err("wrong subject was issued");
    assert_eq!(wrong_subject.code, "conn.issue_outcome_unknown");
    assert!(!wrong_subject.detail.contains(TOKEN));
}

#[test]
fn tcp_connect_at_refuses_a_guest_that_shares_the_hosts_network_namespace() {
    let rig = Box::new();
    rig.write("/proc/self/ns/net", b"host namespace identity");
    std::fs::hard_link(rig.path("/proc/self/ns/net"), rig.path("/proc/4242/ns/net"))
        .expect("shared namespace identity");
    let input = json!({
        "source": "127.0.0.1",
        "destination": "127.0.0.1:99",
        "budget_ms": 5000,
        "connect_ms": 1000,
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
    });
    let failure = crate::tcp_connect_read(&rig, &input).expect_err("shared namespace");
    assert_eq!(failure.code, "tcp.connect.read_failed");
    assert_eq!(rig.queries(), 3);
}

#[test]
fn phpactor_index_runs_a_fixed_index_build_for_the_admitted_guest_account() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert_eq!(argv.get(5).map(String::as_str), Some("local:copy-1"));
        if argv.ends_with(&strings(&["/usr/bin/getent", "--", "passwd", "1000"])) {
            let uid = if guest.invocation.get() == 5 { 0 } else { 1000 };
            let gid = if guest.invocation.get() == 4 { 1002 } else { 1001 };
            return Ok(Exit { code: Some(0), stdout: format!("worker:x:{uid}:{gid}::/home/user:/bin/bash\n").into_bytes(), stderr: Vec::new() });
        }
        assert_eq!(argv.get(11..20), Some(strings(&[
            "/usr/bin/setpriv", "--reuid", "1000", "--regid", "1001", "--init-groups", "--", "/usr/bin/env", "-i",
        ]).as_slice()));
        let code = if argv.iter().any(|arg| arg == "/usr/bin/test") {
            let flag = argv[argv.len()-2].as_str();
            let path = argv.last().unwrap().as_str();
            if guest.invocation.get() == 1 || path.ends_with("/php") || (guest.invocation.get() == 3 && flag == "-L") { 0 } else { 1 }
        } else {
            assert!(argv.ends_with(&strings(&[
                "/usr/bin/env", "--chdir", "/workspace/app", "HOME=/home/user", "USER=worker", "LOGNAME=worker", "PATH=/runtime/bin:/usr/bin",
                "/usr/bin/timeout", "--kill-after=10", "20", "/usr/bin/nice", "-n", "19", "/usr/bin/ionice", "-c", "3",
                "/runtime/bin/phpactor", "index:build", "--no-interaction", "--no-ansi",
            ])));
            0
        };
        Ok(Exit { code: Some(code), stdout: Vec::new(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    let mut input = json!({"at": at(), "user": "worker", "uid": 1000, "gid": 1001, "home": "/home/user", "checkout": "/workspace/app",
        "php": "/runtime/bin/php", "phpactor": "/runtime/bin/phpactor", "phpactor_part": "/runtime/phpactor",
        "search_path": ["/runtime/bin", "/usr/bin"], "seconds": 20});
    assert_eq!(crate::phpactor_index_ensure(&guest, &input).unwrap(), crate::PhpactorIndex::Updated);
    guest.invocation.set(2);
    assert_eq!(crate::phpactor_index_ensure(&guest, &input).unwrap(), crate::PhpactorIndex::Skipped);
    guest.invocation.set(3);
    assert_eq!(crate::phpactor_index_ensure(&guest, &input).unwrap_err().code, "phpactor.index_failed");
    for mismatch in [4, 5] {
        guest.invocation.set(mismatch);
        assert_eq!(crate::phpactor_index_ensure(&guest, &input).unwrap_err().detail, "the admitted guest account does not match");
    }
    input["uid"] = json!(0);
    assert_eq!(crate::phpactor_index_ensure(&guest, &input).unwrap_err().code, "host.input_invalid");
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "index:build")).count(), 1);
}

#[test]
fn php_version_uses_a_fixed_non_root_call_and_returns_only_the_version() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert_eq!(argv.get(5).map(String::as_str), Some("local:copy-1"));
        assert!(argv.ends_with(&strings(&[
            "/usr/bin/setpriv", "--reuid", "1000", "--regid", "1001", "--init-groups", "--",
            "/usr/bin/env", "-i", "HOME=/home/user", "LC_ALL=C", "/runtime/bin/php", "-v",
        ])));
        let banner = if guest.invocation.get() == 1 { "PHP 8.5.2 (cli) (built)\nprivate later line" } else { "other output" };
        Ok(Exit { code: Some(0), stdout: banner.as_bytes().to_vec(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    guest.invocation.set(1);
    let mut input = json!({"at": at(), "uid": 1000, "gid": 1001, "home": "/home/user", "php": "/runtime/bin/php"});
    let answer = crate::php_version_read(&guest, &input).unwrap();
    assert_eq!(serde_json::to_value(answer).unwrap(), json!({"version":"8.5.2"}));
    guest.invocation.set(2);
    assert_eq!(crate::php_version_read(&guest, &input).err().unwrap().code, "php.version_unavailable");
    input["uid"] = json!(0);
    assert_eq!(crate::php_version_read(&guest, &input).err().unwrap().code, "host.input_invalid");
}

#[test]
fn vite_node_select_uses_one_guest_working_directory_and_bounds_the_selection() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert_eq!(argv.get(5).map(String::as_str), Some("local:copy-1"));
        assert!(argv.ends_with(&strings(&[
            "/usr/bin/setpriv", "--reuid", "1000", "--regid", "1001", "--init-groups", "--",
            "/usr/bin/env", "--chdir", "/workspace/app", "HOME=/home/user", "VP_HOME=/private/vite",
            "TMPDIR=/private/cache", "VP_NO_UPDATE_CHECK=1", "PATH=/usr/bin:/bin", "VP_NODE_VERSION=24",
            "/runtime/bin/vp", "env", "current", "node", "--json",
        ])));
        let bin = if guest.invocation.get() == 1 { "/private/vite-other/js_runtime/bin/node" }
            else { "/private/vite/js_runtime/node/24.1.0/bin/node" };
        Ok(Exit {
            code: Some(0),
            stdout: json!({"node": {"version":"24.1.0","bin_path":bin,"source":"VP_NODE_VERSION",
                "source_path":null,"private": "suppressed"}}).to_string().into_bytes(),
            stderr: if guest.invocation.get() == 2 { b"invalid Node version".to_vec() } else { Vec::new() },
        })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    guest.invocation.set(0);
    let mut input = json!({"at": at(), "uid": 1000, "gid": 1001, "home": "/home/user", "store": "/private/vite",
        "cache": "/private/cache", "directory": "/workspace/app", "vite": "/runtime/bin/vp", "version_hint": "24"});
    let result = json!(crate::vite_node_select(&guest, &input).unwrap());
    assert_eq!(result, json!({"version":"24.1.0","bin_path":"/private/vite/js_runtime/node/24.1.0/bin/node",
        "source":"VP_NODE_VERSION","source_path":null}));
    for rejected in [1, 2] {
        guest.invocation.set(rejected);
        assert_eq!(crate::vite_node_select(&guest, &input).unwrap_err().code, "vite.node_unavailable");
    }
    input["uid"] = json!(0);
    assert_eq!(crate::vite_node_select(&guest, &input).unwrap_err().code, "host.input_invalid");
}

#[test]
fn vite_node_install_runs_only_for_an_absent_version_and_verifies_its_binary() {
    fn command(guest: &Box, argv: &[String]) -> Result<Exit, String> {
        assert!(argv.iter().any(|arg| arg == "--init-groups"));
        let code = if argv.ends_with(&strings(&["/runtime/bin/vp", "env", "install", "24.1.0"])) {
            assert!(argv.contains(&"HTTPS_PROXY=http://10.253.1.1:3128".to_owned()));
            assert!(argv.contains(&"NO_PROXY=localhost,127.0.0.1,::1".to_owned()));
            assert!(!argv.iter().any(|arg| arg.starts_with("LD_PRELOAD=")));
            if guest.invocation.get() == 0 {
                guest.invocation.set(1);
            }
            0
        } else {
            assert!(argv.ends_with(&strings(&["/usr/bin/test", "-f", "/private/vite/js_runtime/node/24.1.0/bin/node"])));
            i32::from(guest.invocation.get() != 1)
        };
        Ok(Exit { code: Some(code), stdout: Vec::new(), stderr: Vec::new() })
    }

    let mut guest = Box::new();
    guest.command = Some(command);
    guest.invocation.set(0);
    guest.config = json!({
        "environment.HTTPS_PROXY": "http://10.253.1.1:3128",
        "environment.NO_PROXY": "localhost,127.0.0.1,::1",
        "environment.LD_PRELOAD": "/workspace/lib.so"
    });
    let mut input = json!({"context": {"at": at(), "uid": 1000, "gid": 1001, "home": "/home/user", "store": "/private/vite",
        "cache": "/private/cache", "directory": "/workspace/app", "vite": "/runtime/bin/vp"}, "version": "24.1.0"});
    assert_eq!(crate::vite_node_install(&guest, &input).unwrap(), 1);
    assert_eq!(crate::vite_node_install(&guest, &input).unwrap(), 0);
    assert_eq!(guest.calls.borrow().iter().filter(|argv| argv.iter().any(|arg| arg == "install")).count(), 1);
    guest.invocation.set(2);
    assert_eq!(crate::vite_node_install(&guest, &input).unwrap_err().code, "vite.node_unavailable");
    input["version"] = json!("--help");
    assert_eq!(crate::vite_node_install(&guest, &input).unwrap_err().code, "host.input_invalid");
}

#[test]
fn guest_file_read_lists_one_directory_and_never_follows_its_final_link() {
    let guest = Box::new();
    for name in ["a.php", "b.txt", "folder/nested.php"] {
        guest.write(&format!("/proc/{PID}/root/srv/{name}"), b"proof");
    }
    std::os::unix::fs::symlink("/srv", guest.guest("/etc/linked")).unwrap();
    let observe = |path, after: Option<&str>| {
        let mut order = json!({"at": at(), "path": path, "entries": {"limit": 2}});
        if let Some(after) = after {
            order["entries"]["after"] = json!(after);
        }
        crate::file_read(&guest, &order).map(|answer| json!(answer))
    };
    assert_eq!(
        observe("/srv", None).unwrap(),
        json!({"state":"present", "type":"directory", "listing":{"state":"names", "names":["a.php","b.txt"], "truncated":true}})
    );
    assert_eq!(
        observe("/srv", Some("b.txt")).unwrap(),
        json!({"state":"present", "type":"directory", "listing":{"state":"names", "names":["folder"], "truncated":false}})
    );
    assert_eq!(
        observe("/etc/linked", None).unwrap(),
        json!({"state":"present", "type":"symlink", "listing":{"state":"target", "target":"/srv"}})
    );
    assert_eq!(observe("/etc/linked/a.php", None).unwrap_err().code, "file.read_failed");
    let swap = guest.states.get() + 2;
    guest.hook.set(Some((swap, |guest| guest.pids.replace(vec![5151]).clear())));
    assert_eq!(observe("/srv", None).unwrap_err().code, "file.read_failed");
}

#[test]
fn guest_file_stat_reports_mapped_owner_and_acl_presence_without_following_links() {
    let guest = Box::new();
    let folder = guest.guest("/srv");
    let metadata = folder.metadata().unwrap();
    guest.write("/proc/4242/uid_map", format!("2750 {} 1\n", metadata.uid()).as_bytes());
    guest.write("/proc/4242/gid_map", format!("33 {} 1\n", metadata.gid()).as_bytes());
    std::os::unix::fs::symlink("srv", guest.guest("/link")).unwrap();

    let mut order = json!({"at": at(), "revision": true, "permissions": true, "path": "/srv"});
    let read = |order: &Value| crate::file_stat(&guest, order).map(|answer| json!(answer));
    let before = read(&order).unwrap();
    assert_eq!(
        before["permissions"],
        json!({"uid": 2750, "gid": 33, "mode": format!("{:04o}", metadata.mode() & 0o7777),
            "access_acl": false, "default_acl": false})
    );

    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, mode, id) in [(1u16, 7u16, u32::MAX), (2, 5, 123), (4, 5, u32::MAX), (16, 5, u32::MAX), (32, 0, u32::MAX)] {
        acl.extend(tag.to_le_bytes());
        acl.extend(mode.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    for name in [crate::acl::ACCESS, crate::acl::DEFAULT] {
        rustix::fs::setxattr(&folder, name, &acl, rustix::fs::XattrFlags::empty()).unwrap();
    }
    let after = read(&order).unwrap();
    assert_eq!(after["permissions"]["access_acl"], true);
    assert_eq!(after["permissions"]["default_acl"], true);

    order["path"] = json!("/link");
    assert_eq!(read(&order).unwrap_err().code, "file.stat_failed");
    order["path"] = json!("/srv/missing");
    assert_eq!(read(&order).unwrap(), json!({"status":"absent"}));
}

//! `file.ensure` `link`, `file.read` `seal_to` and `filesystem`, and `hostname.ensure` with `at`, acting inside a verified
//! local container: a scratch root holds the container's `/proc/<pid>` (its `cgroup`, `ns/mnt`, `ns/uts` and `root`) and the
//! executor's `/proc/self/ns`, and `incus query` answers the instance, the server and the state.

use std::cell::RefCell;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{file_ensure, file_read, hostname_ensure, strings, Exit, System};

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
    /// The kernel name in the init's UTS namespace; `lost` drops a set.
    uts: RefCell<String>,
    lost: bool,
    /// The inode of each UTS namespace descriptor the kernel name was read or set through.
    joined: RefCell<Vec<u64>>,
    /// The state queries so far, and what runs on the `n`th, before it answers.
    states: std::cell::Cell<usize>,
    hook: std::cell::Cell<Option<(usize, Hook)>>,
    policy: tempfile::NamedTempFile,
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
            uts: RefCell::new("old".to_owned()),
            lost: false,
            joined: RefCell::default(),
            states: std::cell::Cell::new(0),
            hook: std::cell::Cell::new(None),
            policy: policy_file(POLICY),
        };
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                made.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        for process in ["4242", "5151"] {
            made.write(&format!("/proc/{process}/cgroup"), b"0::/lxc.payload.copies_copy-1/init.scope\n");
        }
        for folder in ["etc/systemd/system/sockets.target.wants", "etc/ssl/certs", "home/agent/.claude", "home/agent/.codex", "home/agent/.agents", "run/key", "srv"] {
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
            return Ok(json!({"type": self.kind, "status": self.status, "location": self.location}).to_string());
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
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        Err(format!("no incus file call may run: {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn link_policy(&self) -> Option<&Path> {
        Some(self.policy.path())
    }

    fn root_ids(&self) -> (u32, u32) {
        (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw())
    }
}

/// The policy the Gateway renders for row 2, as the Node's converge writes it.
pub(super) const POLICY: &str = "# the link destinations\n/home/agent/.claude/CLAUDE.md\n/home/agent/.codex/AGENTS.md\n/home/agent/.claude/skills\n/home/agent/.agents/skills\n/etc/systemd/system/sockets.target.wants/*.socket\n/etc/ssl/certs/*.pem\n/etc/ssl/certs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f].[0-9]\n/etc/ssl/certs/[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f].[0-9][0-9]\n";

/// A policy file with `text`, `0644`.
pub(super) fn policy_file(text: &str) -> tempfile::NamedTempFile {
    let file = tempfile::NamedTempFile::new().expect("a policy");
    std::fs::write(file.path(), text).expect("write");
    std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).expect("mode");
    file
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

fn link(path: &str, target: &str) -> Value {
    json!({"state": "link", "at": at(), "path": path, "target": target})
}

fn ensure(made: &Box, input: &Value) -> Result<u32, &'static str> {
    file_ensure(made, input).map_err(|failure| failure.code)
}

fn target(path: &Path) -> String {
    std::fs::read_link(path).expect("a link").display().to_string()
}

fn fifo(path: &Path) {
    rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, rustix::fs::Mode::from_raw_mode(0o600), 0).expect("a FIFO");
}

/// Every check the container must pass, each failing before any action: the order's link is never made.
#[test]
fn a_container_that_is_not_local_running_and_verified_is_refused_before_any_action() {
    let order = link("/etc/systemd/system/sockets.target.wants/mail.socket", "/etc/systemd/system/mail.socket");
    let made_at = |made: &Box| made.guest("/etc/systemd/system/sockets.target.wants/mail.socket").symlink_metadata().is_ok();
    // A clustered server: the instance's location must be this server's own name.
    for (location, outcome) in [("beast", Ok(1)), ("other", Err("file.ensure_failed")), ("", Err("file.ensure_failed"))] {
        let mut made = Box::new();
        made.clustered = true;
        made.location = location;
        assert_eq!(ensure(&made, &order), outcome, "{location}");
        assert_eq!(made_at(&made), outcome.is_ok(), "{location}");
    }
    // A virtual machine, an instance that does not run, and a pid in another instance's payload cgroup, in a cgroup whose
    // name only starts with the payload's, or in the Node's own.
    let mut vm = Box::new();
    vm.kind = "virtual-machine";
    assert_eq!(ensure(&vm, &order), Err("file.ensure_failed"));
    assert_eq!(vm.queries(), 1, "only the instance query");
    let mut stopped = Box::new();
    stopped.status = "Stopped";
    assert_eq!(ensure(&stopped, &order), Err("file.ensure_failed"));
    for cgroup in ["0::/lxc.payload.copies_other/init.scope\n", "0::/lxc.payload.copies_copy-10/init.scope\n", "0::/system.slice/sshd.service\n", "0::/lxc.payload.copy-1/init.scope\n", ""] {
        let made = Box::new();
        made.write("/proc/4242/cgroup", cgroup.as_bytes());
        assert_eq!(ensure(&made, &order), Err("file.ensure_failed"), "{cgroup}");
        assert!(!made_at(&made), "{cgroup}");
    }
    // An init that shares the executor's mount or UTS namespace.
    for kind in ["mnt", "uts"] {
        let made = Box::new();
        std::fs::remove_file(made.path(&format!("/proc/4242/ns/{kind}"))).expect("rm");
        std::fs::hard_link(made.path(&format!("/proc/self/ns/{kind}")), made.path(&format!("/proc/4242/ns/{kind}"))).expect("the same namespace");
        assert_eq!(ensure(&made, &order), Err("file.ensure_failed"), "{kind}");
        assert!(!made_at(&made), "{kind}");
    }
    // An init that changed during the call fails it.
    let made = Box::new();
    *made.pids.borrow_mut() = vec![PID, 5151];
    assert_eq!(ensure(&made, &order), Err("file.ensure_failed"));
}

#[test]
fn the_payload_cgroup_is_project_qualified_outside_the_default_project() {
    let made = Box::new();
    made.write("/proc/4242/cgroup", b"0::/lxc.payload.copy-1/init.scope\n");
    let order = json!({"state": "link", "at": {"instance": {"project": "default", "name": "copy-1"}}, "path": "/etc/ssl/certs/a.pem", "target": "/x"});
    // The fake answers only the `copies` project, so the call fails on its query; the cgroup rule itself is checked here.
    assert_eq!(ensure(&made, &order), Err("file.ensure_failed"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copy-1/init.scope\n", "lxc.payload.copy-1"));
    assert!(crate::guest::payload_cgroup(b"0::/lxc.payload.copies_copy-1\n", "lxc.payload.copies_copy-1"));
    assert!(!crate::guest::payload_cgroup(b"0::/lxc.monitor.copy-1\n", "lxc.payload.copy-1"));
    assert!(!crate::guest::payload_cgroup(b"1:name=systemd:/lxc.payload.copy-1\n", "lxc.payload.copy-1"));
}

#[test]
fn a_link_at_is_made_kept_and_replaced_through_the_verified_parent_and_never_runs_incus_file() {
    let made = Box::new();
    let path = "/etc/systemd/system/sockets.target.wants/mail.socket";
    assert_eq!(ensure(&made, &link(path, "/etc/systemd/system/mail.socket")), Ok(1));
    assert_eq!(target(&made.guest(path)), "/etc/systemd/system/mail.socket");
    assert_eq!(ensure(&made, &link(path, "/etc/systemd/system/mail.socket")), Ok(0));
    assert_eq!(ensure(&made, &link(path, "../mail.socket")), Ok(1));
    assert_eq!(target(&made.guest(path)), "../mail.socket");
    // Each of the agent links, made and kept.
    for path in ["/home/agent/.claude/CLAUDE.md", "/home/agent/.codex/AGENTS.md", "/home/agent/.claude/skills", "/home/agent/.agents/skills"] {
        assert_eq!(ensure(&made, &link(path, "/srv/agent/AGENTS.md")), Ok(1), "{path}");
        assert_eq!(ensure(&made, &link(path, "/srv/agent/AGENTS.md")), Ok(0), "{path}");
    }
    // The trust links, by their two names.
    assert_eq!(ensure(&made, &link("/etc/ssl/certs/root-ca.pem", "/usr/local/share/ca-certificates/root-ca.crt")), Ok(1));
    assert_eq!(ensure(&made, &link("/etc/ssl/certs/5a8b3c1d.0", "root-ca.pem")), Ok(1));
    // Nothing is left under a temporary name, and no `incus file` call ran (the fake refuses every one).
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc/ssl/certs")).expect("certs").map(|entry| entry.expect("entry").file_name()).collect();
    assert_eq!(left.len(), 2, "{left:?}");
}

#[test]
fn a_link_at_never_replaces_a_file_a_folder_or_a_fifo_and_a_missing_parent_fails() {
    let made = Box::new();
    let wants = "/etc/systemd/system/sockets.target.wants";
    std::fs::write(made.guest(&format!("{wants}/file.socket")), b"kept").expect("a file");
    std::fs::create_dir(made.guest(&format!("{wants}/dir.socket"))).expect("a folder");
    fifo(&made.guest(&format!("{wants}/fifo.socket")));
    for name in ["file", "dir", "fifo"] {
        assert_eq!(ensure(&made, &link(&format!("{wants}/{name}.socket"), "/x")), Err("file.ensure_failed"), "{name}");
    }
    assert_eq!(std::fs::read(made.guest(&format!("{wants}/file.socket"))).expect("kept"), b"kept");
    assert!(made.guest(&format!("{wants}/dir.socket")).is_dir());
    std::fs::remove_dir_all(made.guest("/etc/ssl")).expect("rm");
    assert_eq!(ensure(&made, &link("/etc/ssl/certs/a.pem", "/x")), Err("file.ensure_failed"));
}

/// A link on the way to the parent, an ancestor's included, is never followed: nothing is made where it points.
#[test]
fn a_link_at_refuses_a_parent_reached_through_a_link_and_makes_nothing_where_it_points() {
    let made = Box::new();
    std::fs::create_dir_all(made.guest("/srv/elsewhere/.claude")).expect("elsewhere");
    std::fs::remove_dir_all(made.guest("/home/agent")).expect("rm");
    std::os::unix::fs::symlink("/srv/elsewhere", made.guest("/home/agent")).expect("an ancestor link");
    assert_eq!(ensure(&made, &link("/home/agent/.claude/CLAUDE.md", "/x")), Err("file.ensure_failed"));
    assert!(made.guest("/srv/elsewhere/.claude/CLAUDE.md").symlink_metadata().is_err());
    // The parent itself a link, relative or absolute.
    std::fs::remove_dir_all(made.guest("/etc/ssl/certs")).expect("rm");
    std::fs::create_dir_all(made.guest("/srv/certs")).expect("certs");
    std::os::unix::fs::symlink("../../srv/certs", made.guest("/etc/ssl/certs")).expect("a parent link");
    assert_eq!(ensure(&made, &link("/etc/ssl/certs/a.pem", "/x")), Err("file.ensure_failed"));
    assert!(made.guest("/srv/certs/a.pem").symlink_metadata().is_err());
}

#[test]
fn a_link_at_admits_only_the_row_2_destinations() {
    let made = Box::new();
    for path in [
        "/root/.ssh/authorized_keys",
        "/home/agent/.ssh/authorized_keys",
        "/home/agent/.githooks/pre-commit",
        "/home/agent/.claude/hooks",
        "/home/agent/.claude/settings.json",
        "/home/other/.claude/CLAUDE.md",
        "/root/.claude/CLAUDE.md",
        "/home/agent/.claude/CLAUDE.md/x",
        "/etc/systemd/system/sockets.target.wants/mail.service",
        "/etc/systemd/system/multi-user.target.wants/mail.socket",
        "/etc/systemd/system/sockets.target.wants/.socket",
        "/etc/systemd/system/sockets.target.wants/a/b.socket",
        "/etc/systemd/system/mail.socket",
        "/etc/ssl/certs/../../root/.bashrc",
        "/etc/ssl/certs/x/a.pem",
        "/etc/ssl/certs/.pem",
        "/etc/ssl/certs/5A8B3C1D.0",
        "/etc/ssl/certs/5a8b3c1.0",
        "/etc/ssl/certs/ca-certificates.crt",
        "/srv/workspace/.git/hooks/pre-commit",
        "/etc/sudoers.d/x",
    ] {
        assert_eq!(ensure(&made, &link(path, "/x")), Err("host.input_invalid"), "{path}");
    }
    assert_eq!(made.queries(), 0, "refused before any call");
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
    // `ssl` and `systemd` are the folders `Box::new` makes for the link orders.
    let left: Vec<_> = std::fs::read_dir(made.guest("/etc")).expect("etc").filter_map(Result::ok).map(|entry| entry.file_name()).filter(|name| name != "ssl" && name != "systemd").collect();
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
        assert!(crate::guest::stage(&etc, name, b"evil\n", uid, gid, 0o644).is_err(), "{name}");
    }
    assert_eq!(std::fs::read(made.guest("/srv/victim")).expect("kept"), b"kept");
    assert!(crate::guest::stage(&etc, ".hostname.fresh", b"new\n", uid, gid, 0o600).is_ok());
    assert_eq!(std::fs::metadata(made.guest("/etc/.hostname.fresh")).expect("fresh").mode() & 0o7777, 0o600);
}

/// Stops or runs `hook` at a step of a link order, in this test thread; the hook goes when the guard drops.
struct LinkHook;

impl LinkHook {
    fn set(hook: impl Fn(crate::file::LinkStep) -> bool + 'static) -> Self {
        crate::file::LINK_STEP.with(|step| *step.borrow_mut() = Some(std::boxed::Box::new(hook)));
        Self
    }
}

impl Drop for LinkHook {
    fn drop(&mut self) {
        crate::file::LINK_STEP.with(|step| *step.borrow_mut() = None);
    }
}

/// The names in a container folder.
fn names(made: &Box, folder: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(made.guest(folder)).expect("a folder").map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A second name of another link put at the staging name after `symlinkat`: the order refuses before any owner change, the
/// other link keeps its target, owner and one name, and nothing is made at the destination.
#[test]
fn a_link_at_refuses_a_hard_link_substituted_at_the_staging_name_and_leaves_its_inode_unchanged() {
    let made = Box::new();
    let certs = "/etc/ssl/certs";
    std::os::unix::fs::symlink("/srv/victim-target", made.guest("/srv/victim")).expect("another link");
    let before = std::fs::symlink_metadata(made.guest("/srv/victim")).expect("victim");
    let staging = made.guest(&format!("{certs}/.root-ca.pem.stage"));
    let victim = made.guest("/srv/victim");
    let _hook = LinkHook::set(move |step| {
        if step == crate::file::LinkStep::Staged {
            std::fs::remove_file(&staging).expect("the staged link");
            rustix::fs::linkat(rustix::fs::CWD, &victim, rustix::fs::CWD, &staging, rustix::fs::AtFlags::empty()).expect("a second name");
        }
        false
    });
    assert_eq!(ensure(&made, &link(&format!("{certs}/root-ca.pem"), "/usr/local/share/ca-certificates/root-ca.crt")), Err("file.ensure_failed"));
    let after = std::fs::symlink_metadata(made.guest("/srv/victim")).expect("victim");
    assert_eq!(target(&made.guest("/srv/victim")), "/srv/victim-target");
    assert_eq!((after.ino(), after.uid(), after.gid(), after.nlink()), (before.ino(), before.uid(), before.gid(), 1));
    assert!(names(&made, certs).is_empty(), "{:?}", names(&made, certs));
}

/// An order stopped after `symlinkat` leaves its link at the staging name, and one stopped after the exchange leaves the old
/// link there: the retry removes it first, and no link is left at a name the policy does not list.
#[test]
fn a_retry_of_an_interrupted_link_at_removes_the_staged_or_exchanged_link() {
    let made = Box::new();
    let wants = "/etc/systemd/system/sockets.target.wants";
    let path = format!("{wants}/mail.socket");
    {
        let _hook = LinkHook::set(|step| step == crate::file::LinkStep::Staged);
        assert_eq!(ensure(&made, &link(&path, "/etc/systemd/system/mail.socket")), Err("file.ensure_failed"));
    }
    assert_eq!(names(&made, wants), [".mail.socket.stage"]);
    assert_eq!(ensure(&made, &link(&path, "/etc/systemd/system/mail.socket")), Ok(1));
    assert_eq!(names(&made, wants), ["mail.socket"]);
    {
        let _hook = LinkHook::set(|step| step == crate::file::LinkStep::Exchanged);
        assert_eq!(ensure(&made, &link(&path, "../mail.socket")), Err("file.ensure_failed"));
    }
    assert_eq!(names(&made, wants), [".mail.socket.stage", "mail.socket"]);
    assert_eq!(target(&made.guest(&format!("{wants}/.mail.socket.stage"))), "/etc/systemd/system/mail.socket", "the old link");
    assert_eq!(ensure(&made, &link(&path, "../mail.socket")), Ok(0), "the exchange already took place");
    assert_eq!(names(&made, wants), ["mail.socket"]);
    assert_eq!(target(&made.guest(&path)), "../mail.socket");
    // Anything but a link at the staging name stays, and the order fails before any change.
    std::fs::write(made.guest(&format!("{wants}/.mail.socket.stage")), b"kept").expect("a file");
    assert_eq!(ensure(&made, &link(&path, "/x")), Err("file.ensure_failed"));
    assert_eq!(std::fs::read(made.guest(&format!("{wants}/.mail.socket.stage"))).expect("kept"), b"kept");
    assert_eq!(target(&made.guest(&path)), "../mail.socket");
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

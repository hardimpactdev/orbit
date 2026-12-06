//! `file.line.ensure` and `json.ensure` with `at`, against a verified local container: a scratch root holds its `/proc/<pid>`
//! and the guest files. Host name lookups answer different ids from the guest account files, and an armed write fault stops a
//! staged write or, if a call falls back to `incus file`, truncates the live guest file.

use std::cell::{Cell, RefCell};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{json_ensure, line_ensure, sha256, Exit, System};

const PID: u32 = 4242;

/// What a test does to the container root during staging (when `set_xattr` runs on the staged file).
type StageHook = Box<dyn FnOnce(&Rig)>;

struct Rig {
    root: tempfile::TempDir,
    /// Host name-service lookups. The guest path must not make any.
    lookups: RefCell<Vec<String>>,
    /// State queries so far. `hook_at` is the query, counted from 1, that runs `on_state`.
    states: Cell<usize>,
    hook_at: Cell<usize>,
    on_state: Cell<Option<fn(&Rig)>>,
    /// Bytes a state-query hook writes over a guest path.
    swap: RefCell<Option<(String, Vec<u8>)>>,
    /// One-shot hook run during `set_xattr` on a staged file.
    on_stage: RefCell<Option<StageHook>>,
    /// When set, the `n`th `xattr` read (1-based) answers this value instead of the file's own attribute.
    xattr_reads: Cell<usize>,
    spoof_xattr: RefCell<Option<(usize, Option<Vec<u8>>)>>,
}

impl Rig {
    fn new() -> Self {
        let rig = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            lookups: RefCell::default(),
            states: Cell::new(0),
            hook_at: Cell::new(0),
            on_state: Cell::new(None),
            swap: RefCell::default(),
            on_stage: RefCell::default(),
            xattr_reads: Cell::new(0),
            spoof_xattr: RefCell::default(),
        };
        for process in ["self", "4242"] {
            for kind in ["mnt", "uts"] {
                rig.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
        }
        rig.write(
            "/proc/4242/cgroup",
            b"0::/lxc.payload.copies_copy-1/init.scope\n",
        );
        rig.write("/proc/4242/uid_map", b"         0          0 4294967295\n");
        rig.write("/proc/4242/gid_map", b"         0          0 4294967295\n");
        let (uid, gid) = self_ids();
        rig.write_guest("/etc/passwd", format!("web:x:{uid}:{gid}::/home/web:/bin/sh\nonlyguest:x:{uid}:{gid}::/home/only:/bin/sh\n").as_bytes());
        rig.write_guest(
            "/etc/group",
            format!("staff:x:{gid}:\nonlygroup:x:{gid}:\n").as_bytes(),
        );
        std::fs::create_dir_all(rig.guest("/app")).expect("app");
        rig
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

    fn write_guest(&self, path: &str, bytes: &[u8]) {
        let path = self.guest(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(path, bytes).expect("write");
    }
}

impl System for Rig {
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::Run)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        if argv
            == crate::strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1?project=copies",
            ])
        {
            return Ok(
                json!({"type": "container", "status": "Running", "location": "none"}).to_string(),
            );
        }
        if argv == crate::strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(
                json!({"environment": {"server_name": "beast", "server_clustered": false}})
                    .to_string(),
            );
        }
        if argv
            != crate::strings(&[
                "/usr/bin/incus",
                "query",
                "/1.0/instances/copy-1/state?project=copies",
            ])
        {
            return Err(format!("unexpected {argv:?}"));
        }
        self.states.set(self.states.get() + 1);
        if self.states.get() == self.hook_at.get() {
            if let Some(hook) = self.on_state.get() {
                hook(self);
            }
        }
        Ok(json!({"status": "Running", "pid": PID}).to_string())
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        // A push through `incus file` truncates the live file. An armed fault stops that write after one byte, which is the
        // failure a staged replace must not leave behind.
        if crate::guest::write_fault_armed() {
            if let Some(path) = argv.iter().find_map(|arg| arg.strip_prefix("copy-1")) {
                let bytes = stdin.unwrap_or(b"x");
                std::fs::write(self.guest(path), &bytes[..bytes.len().min(1)])
                    .expect("truncate the live file");
                crate::guest::clear_write_fault();
                return Ok(Exit {
                    code: Some(1),
                    stdout: Vec::new(),
                    stderr: b"stopped\n".to_vec(),
                });
            }
        }
        Err(format!("no incus file call may run: {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        self.lookups.borrow_mut().push(format!("user:{name}"));
        match name {
            "web" | "hostonly" => Ok(self_ids().0.wrapping_add(1)),
            _ => Err(format!("no user {name}")),
        }
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        self.lookups.borrow_mut().push(format!("group:{name}"));
        match name {
            "staff" | "hostonly" => Ok(self_ids().1.wrapping_add(1)),
            _ => Err(format!("no group {name}")),
        }
    }

    fn xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        let count = self.xattr_reads.get() + 1;
        self.xattr_reads.set(count);
        if let Some((at, value)) = self.spoof_xattr.borrow().as_ref() {
            if *at == count {
                return Ok(value.clone());
            }
        }
        crate::acl::read_xattr(fd, name)
    }

    fn set_xattr(&self, fd: std::os::fd::BorrowedFd<'_>, name: &str, value: Option<&[u8]>) -> std::io::Result<()> {
        if let Some(hook) = self.on_stage.borrow_mut().take() {
            hook(self);
        }
        crate::acl::write_xattr(fd, name, value)
    }
}

fn self_ids() -> (u32, u32) {
    (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

fn line_order(path: &str, line: &str) -> Value {
    json!({"path": path, "state": "present", "line": line, "at": at()})
}

fn json_order(path: &str, uid: u32, gid: u32, pointer: &str, value: i64) -> Value {
    json!({"path": path, "at": at(), "owner": {"uid": uid, "gid": gid, "mode": "0640"}, "keys": [{"pointer": pointer, "state": "present", "value": value}]})
}

fn owned(path: &Path) -> (u32, u32, u32) {
    let meta = std::fs::metadata(path).expect("metadata");
    (meta.uid(), meta.gid(), meta.mode() & 0o7777)
}

fn dots(rig: &Rig, dir: &str) -> Vec<String> {
    std::fs::read_dir(rig.guest(dir))
        .expect("dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect()
}

fn swap_live(rig: &Rig) {
    if let Some((path, bytes)) = rig.swap.borrow().clone() {
        std::fs::write(rig.guest(&path), bytes).expect("swap the live file");
    }
}

struct FaultGuard;

impl Drop for FaultGuard {
    fn drop(&mut self) {
        crate::guest::clear_write_fault();
    }
}

#[test]
fn line_and_json_at_edit_the_guest_file_and_leave_the_host_path() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"127.0.0.1 localhost\n");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    let line = line_order("/etc/hosts", "127.0.1.1 guest");
    assert_eq!(line_ensure(&rig, &line), Ok(1));
    assert_eq!(
        std::fs::read(&hosts).expect("hosts"),
        b"127.0.0.1 localhost\n127.0.1.1 guest\n"
    );
    assert_eq!(
        owned(&hosts),
        (uid, gid, 0o640),
        "the guest inode's owner and mode stay"
    );
    assert!(
        !rig.path("/etc/hosts").exists(),
        "the host path is untouched"
    );
    assert_eq!(line_ensure(&rig, &line), Ok(0));
    let settings = rig.guest("/app/settings.json");
    rig.write_guest("/app/settings.json", b"{\"keep\":1}\n");
    let order = json_order("/app/settings.json", uid, gid, "/added", 2);
    assert_eq!(json_ensure(&rig, &order), Ok(1));
    let written: Value =
        serde_json::from_slice(&std::fs::read(&settings).expect("settings")).expect("json");
    assert_eq!(written, json!({"keep": 1, "added": 2}));
    assert_eq!(owned(&settings), (uid, gid, 0o640));
    assert!(!rig.path("/app/settings.json").exists());
    assert_eq!(json_ensure(&rig, &order), Ok(0));
    assert!(
        rig.lookups.borrow().is_empty(),
        "no host name lookup: {:?}",
        rig.lookups.borrow()
    );
    assert!(
        dots(&rig, "/etc").is_empty() && dots(&rig, "/app").is_empty(),
        "no staged name stays"
    );
}

#[test]
fn json_at_uses_the_orders_guest_ids_when_they_differ_from_the_host() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    let settings = rig.guest("/app/settings.json");
    // The host's name service answers different numbers. The order carries the guest's.
    assert_eq!(
        json_ensure(
            &rig,
            &json_order("/app/settings.json", uid, gid, "/added", 1)
        ),
        Ok(1)
    );
    assert_eq!(owned(&settings), (uid, gid, 0o640));
    assert!(
        rig.lookups.borrow().is_empty(),
        "the guest ids were not resolved on the host: {:?}",
        rig.lookups.borrow()
    );
    assert_eq!(
        System::user(&rig, "web").expect("host user"),
        uid.wrapping_add(1)
    );
    assert_eq!(
        System::group(&rig, "staff").expect("host group"),
        gid.wrapping_add(1)
    );
    // A name, a list, or a mode past the permission bits is refused before any lookup or write.
    rig.lookups.borrow_mut().clear();
    let before = std::fs::read(&settings).expect("settings");
    for bad in [
        json!({"path": "/app/settings.json", "at": at(), "owner": {"user": "web", "group": "staff", "mode": "0640"}, "keys": [{"pointer": "/other", "state": "present", "value": 3}]}),
        json!({"path": "/app/settings.json", "at": at(), "owner": [uid, gid, "0640"], "keys": [{"pointer": "/other", "state": "present", "value": 3}]}),
        json!({"path": "/app/settings.json", "at": at(), "owner": {"uid": uid, "gid": gid, "mode": "10000"}, "keys": [{"pointer": "/other", "state": "present", "value": 3}]}),
    ] {
        let failed = json_ensure(&rig, &bad).expect_err("refused");
        assert_eq!(failed.code, "host.input_invalid", "{bad}");
    }
    assert_eq!(std::fs::read(&settings).expect("unchanged"), before);
    assert!(
        rig.lookups.borrow().is_empty(),
        "the host was not asked: {:?}",
        rig.lookups.borrow()
    );
}

#[test]
fn line_and_json_at_refuse_a_hard_linked_guest_inode_before_any_change() {
    let rig = Rig::new();
    let hosts = rig.guest("/etc/hosts");
    let alias = rig.guest("/etc/hosts-alias");
    // The line is already present, so a check that runs only when bytes must change would answer 0.
    rig.write_guest("/etc/hosts", b"127.0.1.1 guest\n");
    std::fs::hard_link(&hosts, &alias).expect("hard link");
    let failed =
        line_ensure(&rig, &line_order("/etc/hosts", "127.0.1.1 guest")).expect_err("shared");
    assert_eq!(failed.code, "file.line_shared");
    assert_eq!(std::fs::read(&hosts).expect("hosts"), b"127.0.1.1 guest\n");
    assert_eq!(std::fs::read(&alias).expect("alias"), b"127.0.1.1 guest\n");
    assert_eq!(std::fs::metadata(&hosts).expect("meta").nlink(), 2);
    let settings = rig.guest("/app/settings.json");
    let other = rig.guest("/app/settings-alias.json");
    // Owner and key already match the guest, so the hard link is the only reason to refuse.
    rig.write_guest("/app/settings.json", b"{\"added\":1}\n");
    std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o640)).expect("mode");
    std::fs::hard_link(&settings, &other).expect("hard link");
    let failed = json_ensure(
        &rig,
        &json_order(
            "/app/settings.json",
            self_ids().0,
            self_ids().1,
            "/added",
            1,
        ),
    )
    .expect_err("shared");
    assert_eq!(failed.code, "json.hard_linked");
    assert_eq!(
        std::fs::read(&settings).expect("settings"),
        b"{\"added\":1}\n"
    );
    assert_eq!(std::fs::read(&other).expect("alias"), b"{\"added\":1}\n");
    assert!(dots(&rig, "/etc").is_empty() && dots(&rig, "/app").is_empty());
}

#[test]
fn line_and_json_at_leave_the_live_file_when_the_staged_write_stops() {
    let rig = Rig::new();
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"keep\n");
    {
        crate::guest::arm_write_fault();
        let _guard = FaultGuard;
        let failed = line_ensure(&rig, &line_order("/etc/hosts", "added")).expect_err("stopped");
        assert_eq!(failed.code, "file.line_failed");
        assert!(
            failed.detail.contains("Input/output error"),
            "{}",
            failed.detail
        );
        assert_eq!(std::fs::read(&hosts).expect("hosts"), b"keep\n");
        assert!(
            dots(&rig, "/etc").is_empty(),
            "the partial file is removed: {:?}",
            dots(&rig, "/etc")
        );
    }
    assert_eq!(line_ensure(&rig, &line_order("/etc/hosts", "added")), Ok(1));
    assert_eq!(std::fs::read(&hosts).expect("hosts"), b"keep\nadded\n");
    let settings = rig.guest("/app/settings.json");
    rig.write_guest("/app/settings.json", b"{\"keep\":1}\n");
    {
        crate::guest::arm_write_fault();
        let _guard = FaultGuard;
        let failed = json_ensure(
            &rig,
            &json_order(
                "/app/settings.json",
                self_ids().0,
                self_ids().1,
                "/added",
                2,
            ),
        )
        .expect_err("stopped");
        assert_eq!(failed.code, "json.ensure_failed");
        assert!(
            failed.detail.contains("Input/output error"),
            "{}",
            failed.detail
        );
        assert_eq!(
            std::fs::read(&settings).expect("settings"),
            b"{\"keep\":1}\n"
        );
        assert!(dots(&rig, "/app").is_empty(), "{:?}", dots(&rig, "/app"));
    }
    assert_eq!(
        json_ensure(
            &rig,
            &json_order(
                "/app/settings.json",
                self_ids().0,
                self_ids().1,
                "/added",
                2
            )
        ),
        Ok(1)
    );
    let written: Value =
        serde_json::from_slice(&std::fs::read(&settings).expect("settings")).expect("json");
    assert_eq!(written["keep"], json!(1));
    assert_eq!(written["added"], json!(2));
}

#[test]
fn line_and_json_at_keep_a_concurrent_edit_despite_from_sha256() {
    let rig = Rig::new();
    let hosts = rig.guest("/etc/hosts");
    let original = b"127.0.0.1 localhost\n";
    rig.write_guest("/etc/hosts", original);
    let mut line = line_order("/etc/hosts", "127.0.1.1 guest");
    line["from_sha256"] = json!(sha256(original));
    *rig.swap.borrow_mut() = Some(("/etc/hosts".to_owned(), b"concurrent\n".to_vec()));
    rig.hook_at.set(2);
    rig.on_state.set(Some(swap_live));
    let failed = line_ensure(&rig, &line).expect_err("conflict");
    assert_eq!(failed.code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&hosts).expect("hosts"), b"concurrent\n");
    assert_eq!(dots(&rig, "/etc"), Vec::<String>::new());
    let settings = rig.guest("/app/settings.json");
    let original = b"{\"keep\":1}\n";
    rig.write_guest("/app/settings.json", original);
    let mut order = json_order(
        "/app/settings.json",
        self_ids().0,
        self_ids().1,
        "/added",
        2,
    );
    order["from_sha256"] = json!(sha256(original));
    rig.states.set(0);
    *rig.swap.borrow_mut() = Some(("/app/settings.json".to_owned(), b"{\"keep\":9}\n".to_vec()));
    let failed = json_ensure(&rig, &order).expect_err("conflict");
    assert_eq!(failed.code, "owned_revision_conflict");
    assert_eq!(
        std::fs::read(&settings).expect("settings"),
        b"{\"keep\":9}\n"
    );
    assert_eq!(dots(&rig, "/app"), Vec::<String>::new());
}

/// A character device node at `path`: `1:5` (`/dev/zero`, which never ends) directly or through `sudo -n mknod`, else a
/// whiteout (`0:0`), which Linux lets a caller without `CAP_MKNOD` make. Else why none can be made here.
fn char_device(path: &Path) -> Result<(), String> {
    use rustix::fs::{makedev, mknodat, FileType, Mode, CWD};
    let mode = Mode::from_raw_mode(0o600);
    let Err(direct) = mknodat(CWD, path, FileType::CharacterDevice, mode, makedev(1, 5)) else {
        return Ok(());
    };
    let sudo = std::process::Command::new("sudo")
        .args(["-n", "mknod", "--", &path.display().to_string(), "c", "1", "5"])
        .stderr(std::process::Stdio::null())
        .status();
    if sudo.as_ref().is_ok_and(std::process::ExitStatus::success) {
        return Ok(());
    }
    mknodat(CWD, path, FileType::CharacterDevice, mode, makedev(0, 0)).map_err(|whiteout| {
        format!("mknod 1:5 failed ({direct}), sudo -n mknod failed ({sudo:?}), and a whiteout failed ({whiteout})")
    })
}

#[test]
fn line_and_json_at_refuse_a_device_a_fifo_and_an_unbounded_read_before_staging() {
    let rig = Rig::new();
    let hosts = rig.guest("/etc/hosts");
    let kept = rig.guest("/etc/kept");
    rig.write_guest("/etc/kept", b"kept\n");
    std::os::unix::fs::symlink("/etc/kept", &hosts).expect("a link");
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "added")).expect_err("link");
    assert_eq!(failed.code, "file.line_link");
    assert_eq!(std::fs::read(&kept).expect("target"), b"kept\n");
    let failed = json_ensure(
        &rig,
        &json_order("/etc/hosts", self_ids().0, self_ids().1, "/added", 1),
    )
    .expect_err("link");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(failed.detail.contains("symlink"), "{}", failed.detail);
    assert_eq!(std::fs::read(&kept).expect("target"), b"kept\n");
    std::fs::remove_file(&hosts).expect("unlink");
    std::fs::create_dir(&hosts).expect("a folder");
    assert_eq!(
        line_ensure(&rig, &line_order("/etc/hosts", "added"))
            .expect_err("folder")
            .code,
        "file.line_not_file"
    );
    std::fs::remove_dir(&hosts).expect("rmdir");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &hosts,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .expect("a FIFO");
    let started = std::time::Instant::now();
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "added")).expect_err("fifo");
    assert_eq!(failed.code, "file.line_not_file");
    assert!(failed.detail.contains("fifo"), "{}", failed.detail);
    let failed = json_ensure(
        &rig,
        &json_order("/etc/hosts", self_ids().0, self_ids().1, "/added", 1),
    )
    .expect_err("fifo");
    assert!(failed.detail.contains("fifo"), "{}", failed.detail);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a FIFO is not opened for reading"
    );
    std::fs::remove_file(&hosts).expect("rm fifo");
    if let Err(why) = char_device(&hosts) {
        // An unprivileged container, such as a migration clone, refuses every character device node, the whiteout included.
        eprintln!("skipping the character device case: {why}");
        return;
    }
    let started = std::time::Instant::now();
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "added")).expect_err("device");
    assert_eq!(failed.code, "file.line_not_file");
    assert!(failed.detail.contains("char_device"), "{}", failed.detail);
    let failed = json_ensure(
        &rig,
        &json_order("/etc/hosts", self_ids().0, self_ids().1, "/added", 1),
    )
    .expect_err("device");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(failed.detail.contains("char_device"), "{}", failed.detail);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a device is not read"
    );
    std::fs::remove_file(&hosts).expect("rm device");
}

#[test]
fn line_and_json_at_refuse_a_file_past_the_read_bound_before_staging() {
    let rig = Rig::new();
    let hosts = rig.guest("/etc/hosts");
    let big = vec![b'a'; crate::guest::EDIT_BOUND + 1];
    rig.write_guest("/etc/hosts", &big);
    rig.write_guest("/app/settings.json", &big);
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "added")).expect_err("bound");
    assert_eq!(failed.code, "file.line_failed");
    assert!(
        failed.detail.contains("larger than the read bound"),
        "{}",
        failed.detail
    );
    assert_eq!(
        std::fs::metadata(&hosts).expect("meta").len(),
        u64::try_from(big.len()).expect("length")
    );
    let failed = json_ensure(
        &rig,
        &json_order(
            "/app/settings.json",
            self_ids().0,
            self_ids().1,
            "/added",
            1,
        ),
    )
    .expect_err("bound");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(
        failed.detail.contains("larger than the read bound"),
        "{}",
        failed.detail
    );
    assert_eq!(
        std::fs::metadata(rig.guest("/app/settings.json"))
            .expect("meta")
            .len(),
        u64::try_from(big.len()).expect("length")
    );
    assert!(dots(&rig, "/etc").is_empty() && dots(&rig, "/app").is_empty());
}

#[test]
fn line_at_answers_absent_for_a_missing_file_without_writing() {
    let rig = Rig::new();
    let absent = json!({"path": "/etc/hosts", "state": "absent", "line": "gone", "at": at()});
    assert_eq!(line_ensure(&rig, &absent), Ok(0));
    assert!(rig.guest("/etc/hosts").symlink_metadata().is_err());
    let present = line_ensure(&rig, &line_order("/etc/missing", "added")).expect_err("missing");
    assert_eq!(present.code, "file.line_missing");
}

/// An access or default list in the kernel's version 2 format: owner `rw`, user 65534 `r`, group `r`, mask `r`, other none.
fn named_reader() -> Vec<u8> {
    let entries: [(u16, u16, u32); 5] = [
        (0x01, 6, u32::MAX),
        (0x02, 4, 65534),
        (0x04, 4, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ];
    entries.iter().fold(2_u32.to_le_bytes().to_vec(), |mut bytes, (tag, perm, id)| {
        bytes.extend_from_slice(&tag.to_le_bytes());
        bytes.extend_from_slice(&perm.to_le_bytes());
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes
    })
}

fn attribute(path: &Path, name: &str) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).expect("open");
    crate::acl::read_xattr(std::os::fd::AsFd::as_fd(&file), name).expect("xattr")
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) {
    let file = std::fs::File::open(path).expect("open");
    crate::acl::write_xattr(std::os::fd::AsFd::as_fd(&file), name, Some(value)).expect("set xattr");
}

#[test]
fn map_id_translates_shifted_ranges_and_refuses_unmapped_or_malformed() {
    let shifted = b"         0     100000      65536\n";
    assert_eq!(crate::guest::map_id(shifted, 0, "uid_map"), Ok(100_000));
    assert_eq!(crate::guest::map_id(shifted, 1000, "uid_map"), Ok(101_000));
    assert_eq!(crate::guest::map_id(shifted, 65535, "uid_map"), Ok(165_535));
    assert!(crate::guest::map_id(shifted, 65536, "uid_map").is_err());

    let multi = b"0 100000 1000\n1000 200000 1\n1001 101001 64535\n";
    assert_eq!(crate::guest::map_id(multi, 999, "uid_map"), Ok(100_999));
    assert_eq!(crate::guest::map_id(multi, 1000, "uid_map"), Ok(200_000));
    assert_eq!(crate::guest::map_id(multi, 1001, "uid_map"), Ok(101_001));
    assert!(crate::guest::map_id(multi, 65536, "uid_map").is_err());

    let identity = b"         0          0 4294967295\n";
    assert_eq!(crate::guest::map_id(identity, 0, "uid_map"), Ok(0));
    assert_eq!(crate::guest::map_id(identity, u32::MAX - 1, "uid_map"), Ok(u32::MAX - 1));
    assert!(crate::guest::map_id(identity, u32::MAX, "uid_map").is_err());

    assert_eq!(crate::guest::unmap_id(shifted, 100_000, "uid_map"), Ok(0));
    assert_eq!(crate::guest::unmap_id(shifted, 101_000, "uid_map"), Ok(1000));
    assert_eq!(crate::guest::unmap_id(shifted, 165_535, "uid_map"), Ok(65535));
    assert!(crate::guest::unmap_id(shifted, 99_999, "uid_map").is_err());
    assert!(crate::guest::unmap_id(shifted, 165_536, "uid_map").is_err());
    assert!(crate::guest::unmap_id(shifted, u32::MAX, "uid_map").is_err());

    assert_eq!(crate::guest::unmap_id(multi, 100_999, "uid_map"), Ok(999));
    assert_eq!(crate::guest::unmap_id(multi, 200_000, "uid_map"), Ok(1000));
    assert_eq!(crate::guest::unmap_id(multi, 101_001, "uid_map"), Ok(1001));

    assert_eq!(crate::guest::unmap_id(identity, 0, "uid_map"), Ok(0));
    assert_eq!(crate::guest::unmap_id(identity, u32::MAX - 1, "uid_map"), Ok(u32::MAX - 1));
    assert!(crate::guest::unmap_id(identity, u32::MAX, "uid_map").is_err());

    let overflow = b"4294967290 100 10\n";
    assert_eq!(crate::guest::unmap_id(overflow, 100, "uid_map"), Ok(4_294_967_290));
    assert!(crate::guest::unmap_id(overflow, 106, "uid_map").is_err());

    for bad in [
        &b""[..],
        b"0 100000\n",
        b"0 100000 65536 extra\n",
        b"0 nope 65536\n",
        b"0 100000 65536\ngarbage\n",
        b"0 4294967290 100\n",
        b"\xff\xfe",
    ] {
        assert!(crate::guest::map_id(bad, 5, "uid_map").is_err(), "{bad:?}");
        assert!(crate::guest::unmap_id(bad, 5, "uid_map").is_err(), "{bad:?}");
    }
}

#[test]
fn json_at_translates_guest_ids_through_shifted_uid_and_gid_maps() {
    let rig = Rig::new();
    let (own_user, own_group) = self_ids();
    // Pick distinct non-zero offsets for uid_map and gid_map whose mapped host ids our process can fchown to.
    let (guest_user, user_offset, host_user) = if own_user == 0 {
        (1000, 100_000, 101_000)
    } else {
        let guest = own_user / 2;
        (guest, own_user - guest, own_user)
    };
    let (guest_group, group_offset, host_group) = if own_group == 0 {
        (2000, 200_000, 202_000)
    } else {
        let guest = own_group / 3;
        (guest, own_group - guest, own_group)
    };
    assert!(user_offset > 0 && group_offset > 0 && guest_user != host_user && guest_group != host_group);
    rig.write("/proc/4242/uid_map", format!("         0 {user_offset:>10}      65536\n").as_bytes());
    rig.write("/proc/4242/gid_map", format!("         0 {group_offset:>10}      65536\n").as_bytes());

    let settings = rig.guest("/app/settings.json");
    let order = json_order("/app/settings.json", guest_user, guest_group, "/added", 1);
    assert_eq!(json_ensure(&rig, &order), Ok(1));
    assert_eq!(owned(&settings), (host_user, host_group, 0o640));
    assert_eq!(json_ensure(&rig, &order), Ok(0), "idempotent repeat compares translated host ids");
    assert_eq!(rig.lookups.borrow().clone(), Vec::<String>::new());

    // Unmapped guest uid or gid refuses before writing.
    let before = std::fs::read(&settings).expect("settings");
    for (uid, gid) in [(70_000, guest_group), (guest_user, 70_000)] {
        let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 2)).expect_err("unmapped");
        assert_eq!(failed.code, "json.ensure_failed");
    }
    assert_eq!(std::fs::read(&settings).expect("unchanged"), before);

    // Malformed id map refuses before writing.
    rig.write("/proc/4242/uid_map", b"malformed\n");
    let failed = json_ensure(&rig, &json_order("/app/settings.json", guest_user, guest_group, "/added", 2)).expect_err("bad map");
    assert_eq!(failed.code, "json.ensure_failed");
    assert_eq!(std::fs::read(&settings).expect("unchanged"), before);
    assert_eq!(dots(&rig, "/app"), Vec::<String>::new());
}

#[test]
fn line_at_keeps_the_host_inode_owner_on_a_shifted_map() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    // A translation of the inode's own host ids would shift them by +50 and fail fchown or write the wrong owner.
    rig.write("/proc/4242/uid_map", format!("0 {} 65536\n", uid.wrapping_add(50)).as_bytes());
    rig.write("/proc/4242/gid_map", format!("0 {} 65536\n", gid.wrapping_add(50)).as_bytes());
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"127.0.0.1 localhost\n");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    assert_eq!(line_ensure(&rig, &line_order("/etc/hosts", "127.0.1.1 guest")), Ok(1));
    assert_eq!(owned(&hosts), (uid, gid, 0o640));
}

#[test]
fn line_and_json_at_preserve_existing_access_acls_and_ignore_default_acls() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"127.0.0.1 localhost\n");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    set_attribute(&hosts, crate::acl::ACCESS, &named_reader());

    let line = line_order("/etc/hosts", "127.0.1.1 guest");
    assert_eq!(line_ensure(&rig, &line), Ok(1));
    assert_eq!(attribute(&hosts, crate::acl::ACCESS), Some(named_reader()), "line edit keeps access ACL");
    assert_eq!(owned(&hosts), (uid, gid, 0o640));
    assert_eq!(line_ensure(&rig, &line), Ok(0));

    let settings = rig.guest("/app/settings.json");
    rig.write_guest("/app/settings.json", b"{\"keep\":1}\n");
    std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o640)).expect("mode");
    set_attribute(&settings, crate::acl::ACCESS, &named_reader());

    let order = json_order("/app/settings.json", uid, gid, "/added", 2);
    assert_eq!(json_ensure(&rig, &order), Ok(1));
    assert_eq!(attribute(&settings, crate::acl::ACCESS), Some(named_reader()), "json edit keeps access ACL");
    assert_eq!(owned(&settings), (uid, gid, 0o640));
    assert_eq!(json_ensure(&rig, &order), Ok(0));

    // A mode change on a JSON file with an ACL updates the mode and mask while keeping named entries.
    let tighten = json!({"path": "/app/settings.json", "at": at(), "owner": {"uid": uid, "gid": gid, "mode": "0600"}, "keys": [{"pointer": "/added", "state": "present", "value": 2}]});
    assert_eq!(json_ensure(&rig, &tighten), Ok(1));
    assert_eq!(owned(&settings), (uid, gid, 0o600));
    let tightened_acl = attribute(&settings, crate::acl::ACCESS).expect("named entry remains");
    assert!(tightened_acl.windows(4).any(|chunk| chunk == 65534_u32.to_le_bytes()), "named user 65534 stays");

    // Files without an access ACL do not inherit the parent folder's default ACL on edit.
    let plain_hosts = rig.guest("/etc/no-acl");
    let plain_json = rig.guest("/app/no-acl.json");
    rig.write_guest("/etc/no-acl", b"a\n");
    rig.write_guest("/app/no-acl.json", b"{\"keep\":1}\n");
    std::fs::set_permissions(&plain_hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    std::fs::set_permissions(&plain_json, std::fs::Permissions::from_mode(0o640)).expect("mode");
    set_attribute(&rig.guest("/etc"), crate::acl::DEFAULT, &named_reader());
    set_attribute(&rig.guest("/app"), crate::acl::DEFAULT, &named_reader());
    assert_eq!(line_ensure(&rig, &line_order("/etc/no-acl", "b")), Ok(1));
    assert_eq!(attribute(&plain_hosts, crate::acl::ACCESS), None);
    assert_eq!(owned(&plain_hosts), (uid, gid, 0o640));
    assert_eq!(json_ensure(&rig, &json_order("/app/no-acl.json", uid, gid, "/added", 3)), Ok(1));
    assert_eq!(attribute(&plain_json, crate::acl::ACCESS), None);
    assert_eq!(owned(&plain_json), (uid, gid, 0o640));
}

#[test]
fn line_and_json_at_detect_concurrent_acl_change_and_check_acl_on_read_back() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"127.0.0.1 localhost\n");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    *rig.on_stage.borrow_mut() = Some(Box::new(|rig| {
        set_attribute(&rig.guest("/etc/hosts"), crate::acl::ACCESS, &named_reader());
    }));
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "127.0.1.1 guest")).expect_err("acl conflict");
    assert_eq!(failed.code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&hosts).expect("hosts"), b"127.0.0.1 localhost\n");
    assert_eq!(attribute(&hosts, crate::acl::ACCESS), Some(named_reader()));
    assert_eq!(dots(&rig, "/etc"), Vec::<String>::new());

    let settings = rig.guest("/app/settings.json");
    rig.write_guest("/app/settings.json", b"{\"keep\":1}\n");
    std::fs::set_permissions(&settings, std::fs::Permissions::from_mode(0o640)).expect("mode");
    *rig.on_stage.borrow_mut() = Some(Box::new(|rig| {
        set_attribute(&rig.guest("/app/settings.json"), crate::acl::ACCESS, &named_reader());
    }));
    let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 2)).expect_err("acl conflict");
    assert_eq!(failed.code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&settings).expect("settings"), b"{\"keep\":1}\n");
    assert_eq!(attribute(&settings, crate::acl::ACCESS), Some(named_reader()));
    assert_eq!(dots(&rig, "/app"), Vec::<String>::new());

    // Read-back checks the access ACL (xattr read #4 is the post-rename read-back: 1=place, 2=stage, 3=live check, 4=read-back).
    rig.xattr_reads.set(0);
    *rig.spoof_xattr.borrow_mut() = Some((4, None));
    let failed = line_ensure(&rig, &line_order("/etc/hosts", "127.0.1.1 guest")).expect_err("read-back");
    assert_eq!(failed.code, "file.line_failed");
    assert!(failed.detail.contains("read-back"), "{}", failed.detail);

    rig.xattr_reads.set(0);
    *rig.spoof_xattr.borrow_mut() = Some((4, None));
    let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 2)).expect_err("read-back");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(failed.detail.contains("read-back"), "{}", failed.detail);
}

struct CommitGuard;

impl Drop for CommitGuard {
    fn drop(&mut self) {
        crate::guest::clear_commit_hook();
    }
}

#[test]
fn json_at_keeps_a_file_that_appears_before_the_create_renames() {
    let rig = Rig::new();
    let settings = rig.guest("/app/settings.json");
    let appeared = b"{\"appeared\":1}\n";
    crate::guest::arm_commit_hook({
        let settings = settings.clone();
        let bytes = appeared.to_vec();
        move || {
            std::fs::write(&settings, bytes).expect("a file appears");
        }
    });
    let _guard = CommitGuard;
    let (uid, gid) = self_ids();
    let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 1)).expect_err("conflict");
    assert_eq!(failed.code, "owned_revision_conflict");
    assert_eq!(std::fs::read(&settings).expect("kept"), appeared);
    assert!(dots(&rig, "/app").is_empty(), "{:?}", dots(&rig, "/app"));
}

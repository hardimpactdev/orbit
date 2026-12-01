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
    /// `volatile.last_state.idmap` text, when the instance records one.
    idmap: RefCell<Option<String>>,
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
            idmap: RefCell::default(),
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
            let mut info = json!({"type": "container", "status": "Running", "location": "none"});
            if let Some(map) = self.idmap.borrow().clone() {
                info["config"] = json!({"volatile.last_state.idmap": map});
            }
            return Ok(info.to_string());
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
    let status = std::process::Command::new("sudo")
        .args([
            "-n",
            "mknod",
            "--",
            &hosts.display().to_string(),
            "c",
            "1",
            "5",
        ])
        .status()
        .expect("sudo");
    assert!(status.success(), "mknod");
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

/// One user range and one group range. Each pair is the id on disk, then the id inside the instance.
fn idmap(user: (u32, u32), group: (u32, u32)) -> String {
    format!(
        r#"[{{"Isuid":true,"Isgid":false,"Hostid":{},"Nsid":{},"Maprange":1}},{{"Isuid":false,"Isgid":true,"Hostid":{},"Nsid":{},"Maprange":1}}]"#,
        user.0, user.1, group.0, group.1,
    )
}

#[test]
fn json_at_shifts_guest_ids_through_the_instance_map() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    let user_inside = uid.wrapping_add(1000);
    let group_inside = gid.wrapping_add(2000);
    assert_ne!((user_inside, group_inside), (uid, gid), "the map has to shift");
    *rig.idmap.borrow_mut() = Some(idmap((uid, user_inside), (gid, group_inside)));
    let settings = rig.guest("/app/settings.json");
    let order = json_order("/app/settings.json", user_inside, group_inside, "/added", 1);
    assert_eq!(json_ensure(&rig, &order), Ok(1));
    assert_eq!(owned(&settings), (uid, gid, 0o640), "the file is owned by the host ids the map names");
    assert_eq!(json_ensure(&rig, &order), Ok(0), "a repeat compares the shifted host ids");
    assert!(rig.lookups.borrow().is_empty(), "no host name lookup: {:?}", rig.lookups.borrow());
}

#[test]
fn json_at_leaves_an_id_outside_the_map_unchanged() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    *rig.idmap.borrow_mut() = Some(idmap((uid.wrapping_add(9), uid.wrapping_add(7)), (gid.wrapping_add(9), gid.wrapping_add(7))));
    let settings = rig.guest("/app/settings.json");
    assert_eq!(json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 1)), Ok(1));
    assert_eq!(owned(&settings), (uid, gid, 0o640));
}

#[test]
fn line_at_keeps_the_host_inode_owner_on_a_shifted_map() {
    let rig = Rig::new();
    let (uid, gid) = self_ids();
    // A translation of the inode's own ids would chown them to uid+50 and gid+50.
    *rig.idmap.borrow_mut() = Some(idmap((uid.wrapping_add(50), uid), (gid.wrapping_add(50), gid)));
    let hosts = rig.guest("/etc/hosts");
    rig.write_guest("/etc/hosts", b"127.0.0.1 localhost\n");
    std::fs::set_permissions(&hosts, std::fs::Permissions::from_mode(0o640)).expect("mode");
    assert_eq!(line_ensure(&rig, &line_order("/etc/hosts", "127.0.1.1 guest")), Ok(1));
    assert_eq!(owned(&hosts), (uid, gid, 0o640));
}

#[test]
fn json_at_refuses_an_id_map_that_does_not_parse_before_a_write() {
    let rig = Rig::new();
    *rig.idmap.borrow_mut() = Some("not a map".to_owned());
    let (uid, gid) = self_ids();
    let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 1)).expect_err("map");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(failed.detail.contains("volatile.last_state.idmap"), "{}", failed.detail);
    assert!(rig.guest("/app/settings.json").symlink_metadata().is_err());
    assert!(dots(&rig, "/app").is_empty(), "{:?}", dots(&rig, "/app"));
}

#[test]
fn json_at_refuses_an_id_map_range_that_overflows_before_a_write() {
    let rig = Rig::new();
    *rig.idmap.borrow_mut() = Some(r#"[{"Isuid":true,"Isgid":false,"Hostid":4294967295,"Nsid":0,"Maprange":2}]"#.to_owned());
    let (uid, gid) = self_ids();
    let failed = json_ensure(&rig, &json_order("/app/settings.json", uid, gid, "/added", 1)).expect_err("overflow");
    assert_eq!(failed.code, "json.ensure_failed");
    assert!(failed.detail.contains("overflows"), "{}", failed.detail);
    assert!(rig.guest("/app/settings.json").symlink_metadata().is_err());
    assert!(dots(&rig, "/app").is_empty(), "{:?}", dots(&rig, "/app"));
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

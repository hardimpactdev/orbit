//! `file.read` with `filesystem` and `seal_to`, and `systemd.unit.restart` with a nested `at`.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use crypto_box::SecretKey;
use serde_json::{json, Value};

use crate::{file_read, strings, unit_restart, Attempt, Exit, System};

/// A scratch root, `incus query` answers of one instance, and an inner Incus with one unit behind a nested socket.
struct Host {
    root: tempfile::TempDir,
    pids: RefCell<Vec<u32>>,
    status: &'static str,
    /// The inner Incus's status of the nested instance; `None` when it has none.
    nested_status: Option<&'static str>,
    invocation: Rc<RefCell<u32>>,
    calls: Rc<RefCell<Vec<Vec<String>>>>,
    clock: RefCell<Instant>,
    /// What `incus query` answers as the instance's `type`.
    kind: &'static str,
}

/// The inner Incus of [`Host`], sharing its calls and its unit's run.
struct Inner {
    root: String,
    socket: String,
    status: Option<&'static str>,
    invocation: Rc<RefCell<u32>>,
    calls: Rc<RefCell<Vec<Vec<String>>>>,
}

impl Host {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            pids: RefCell::new(vec![4242]),
            status: "Running",
            nested_status: Some("Running"),
            invocation: Rc::default(),
            calls: Rc::default(),
            clock: RefCell::new(Instant::now()),
            kind: "container",
        }
        .with_namespaces()
    }

    /// Distinct namespace files for the executor and each init pid the tests use, as `/proc/<pid>/ns/<kind>` shows them.
    fn with_namespaces(self) -> Self {
        *self.invocation.borrow_mut() = 1;
        for process in ["self", "4242", "5151"] {
            for kind in ["mnt", "uts"] {
                self.write(&format!("/proc/{process}/ns/{kind}"), process.as_bytes());
            }
            self.write(&format!("/proc/{process}/cgroup"), b"0::/lxc.payload.copies_copy-1/init.scope\n");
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
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::Run)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if argv == strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1?project=copies"]) {
            return Ok(json!({"type": self.kind, "status": self.status, "location": "none"}).to_string());
        }
        if argv == strings(&["/usr/bin/incus", "query", "/1.0"]) {
            return Ok(json!({"environment": {"server_name": "beast", "server_clustered": false}}).to_string());
        }
        if argv != strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"]) {
            return Err(format!("unexpected {argv:?}"));
        }
        let mut pids = self.pids.borrow_mut();
        let pid = if pids.len() > 1 { pids.remove(0) } else { pids[0] };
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

    fn inner_incus(&self, socket_root: &str, socket: &str) -> Result<Box<dyn crate::InnerIncus>, String> {
        self.calls.borrow_mut().push(strings(&["open", socket_root, socket]));
        Ok(Box::new(Inner {
            root: socket_root.to_owned(),
            socket: socket.to_owned(),
            status: self.nested_status,
            invocation: Rc::clone(&self.invocation),
            calls: Rc::clone(&self.calls),
        }))
    }
}

impl crate::InnerIncus for Inner {
    fn status(&self, project: &str, name: &str, _limit: Duration) -> Result<Option<String>, String> {
        self.calls.borrow_mut().push(strings(&["status", &self.root, &self.socket, project, name]));
        Ok(self.status.map(str::to_owned))
    }

    fn exec(&self, project: &str, name: &str, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push([strings(&["exec", &self.root, &self.socket, project, name]), argv.to_vec()].concat());
        let head = strings(&["/usr/bin/env", "-i", "/usr/bin/timeout", &crate::at::seconds(limit), "/usr/bin/systemctl"]);
        let Some(rest) = argv.strip_prefix(head.as_slice()) else { return Err("not the fixed command".to_owned()) };
        let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
        match rest.as_slice() {
            ["show", _, "--", "gateway-serve.service"] => Ok(format!(
                "LoadState=loaded\nActiveState=active\nInvocationID={:032x}\nActiveEnterTimestampMonotonic={}\nMainPID=7\n",
                *self.invocation.borrow(),
                *self.invocation.borrow() * 100
            )),
            ["restart", "--no-block", "--", "gateway-serve.service"] => {
                *self.invocation.borrow_mut() += 1;
                Ok(String::new())
            }
            _ => Err(format!("exit 1: unexpected {rest:?}")),
        }
    }
}

fn secret() -> SecretKey {
    SecretKey::from([7; 32])
}

pub(super) fn recipient() -> String {
    STANDARD.encode(secret().public_key().as_bytes())
}

/// The bytes a sealed answer holds, opened with the test's key.
pub(super) fn open(answer: &str) -> Vec<u8> {
    let value: Value = serde_json::from_str(answer).expect("JSON");
    let sealed = STANDARD.decode(value["content"]["sealed"].as_str().expect("sealed")).expect("base64");
    secret().unseal(&sealed).expect("opens with the Gateway's key")
}

fn answer(host: &Host, input: &Value) -> Result<String, &'static str> {
    file_read(host, input).map(|read| serde_json::to_string(&read).expect("JSON")).map_err(|failure| failure.code)
}

const ENV: &[u8] = b"APP_KEY=base64:c2VjcmV0\nDB_PASSWORD=hunter2-secret\nREDIS_PASSWORD=r3dis-secret\n";

#[test]
fn file_read_seal_to_answers_the_range_sealed_to_the_key_and_never_its_clear_bytes() {
    let host = Host::new();
    host.write("/srv/app/.env", ENV);
    let read = file_read(&host, &json!({"path": "/srv/app/.env", "content": {"offset": 0, "length": 32768}, "seal_to": recipient()})).expect("a read");
    let text = serde_json::to_string(&read).expect("JSON");
    // Neither the bytes, nor any secret in them, nor their base64 is in the answer, the receipt the executor would send.
    for clear in [String::from_utf8_lossy(ENV).into_owned(), "hunter2-secret".to_owned(), "r3dis-secret".to_owned(), STANDARD.encode(ENV)] {
        assert!(!text.contains(&clear), "{clear} in {text}");
    }
    assert!(!text.contains("\"base64\""), "{text}");
    let value: Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(value["sha256"], crate::sha256(ENV));
    assert_eq!(value["content"]["length"], ENV.len());
    assert_eq!(value["size"], ENV.len());
    let sealed = STANDARD.decode(value["content"]["sealed"].as_str().expect("sealed")).expect("base64");
    assert_eq!(secret().unseal(&sealed).expect("opens with the Gateway's key"), ENV);
    // A failure's detail names the path, never the content.
    let failure = file_read(&host, &json!({"path": "/srv/app", "content": {"offset": 0, "length": 16}, "seal_to": recipient()})).expect_err("a folder");
    assert_eq!(failure.code, "file.read_failed");
    assert!(!failure.detail.contains("secret"), "{}", failure.detail);
}

#[test]
fn file_read_seal_to_refuses_without_content_or_a_contributory_key_and_without_it_answers_as_before() {
    let host = Host::new();
    host.write("/srv/app/.env", ENV);
    let range = json!({"offset": 0, "length": 64});
    for input in [
        json!({"path": "/srv/app/.env", "seal_to": recipient()}),
        json!({"path": "/srv/app/.env", "content": range, "seal_to": null}),
        json!({"path": "/srv/app/.env", "content": range, "seal_to": "short"}),
        json!({"path": "/srv/app/.env", "content": range, "seal_to": STANDARD.encode([0_u8; 32])}),
        json!({"path": "/srv/app/.env", "content": range, "seal_to": [recipient()]}),
    ] {
        assert_eq!(answer(&host, &input), Err("host.input_invalid"), "{input}");
    }
    // Without `seal_to` the answer is the clear range, byte for byte as before the option.
    let clear = answer(&host, &json!({"path": "/srv/app/.env", "content": {"offset": 0, "length": 8}})).expect("a read");
    let expected = format!(
        r#"{{"state":"present","type":"file","sha256":"{}","uid":{},"gid":{},"mode":"{}","content":{{"offset":0,"length":8,"base64":"{}"}},"size":{}}}"#,
        crate::sha256(ENV),
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
        serde_json::from_str::<Value>(&clear).expect("JSON")["mode"].as_str().expect("mode"),
        STANDARD.encode(&ENV[..8]),
        ENV.len()
    );
    assert_eq!(clear, expected);
}

/// The file system type of a Node path, as the test reads it itself.
fn magic(path: &Path) -> u64 {
    u64::try_from(rustix::fs::statfs(path).expect("statfs").f_type).expect("a positive magic number")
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
    assert_eq!(answer(&host, &json!({"path": "/run/key", "filesystem": true})), Ok(format!(r#"{{"state":"present","filesystem":"{expected}"}}"#)));
    assert_eq!(answer(&host, &json!({"path": "/run/missing", "filesystem": true})), Ok(json!({"state": "absent"}).to_string()));
    // A tmpfs on this host answers `tmpfs`, by its own magic number.
    if Path::new("/dev/shm").is_dir() && magic(Path::new("/dev/shm")) == 0x0102_1994 {
        let real = Real(Host::new());
        assert_eq!(file_read(&real, &json!({"path": "/dev/shm", "filesystem": true})).map(|read| serde_json::to_value(read).expect("JSON")).map_err(|f| f.code), Ok(json!({"state": "present", "filesystem": "tmpfs"})));
    }
}

#[test]
fn file_read_filesystem_at_resolves_under_the_init_root_and_keeps_every_link_inside_it() {
    let host = Host::new();
    // The instance's root as `/proc/<init pid>/root` shows it.
    host.write("/proc/4242/root/run/key/club", b"k");
    std::os::unix::fs::symlink("/../../../../etc", host.path("/proc/4242/root/run/up")).expect("a link");
    let at = json!({"instance": {"project": "copies", "name": "copy-1"}});
    let expected = named(magic(host.root.path()));
    assert_eq!(answer(&host, &json!({"path": "/run/key", "filesystem": true, "at": at})), Ok(format!(r#"{{"state":"present","filesystem":"{expected}"}}"#)));
    // A link on the way is never followed, inside the root or out of it: the read fails.
    assert_eq!(answer(&host, &json!({"path": "/run/up/passwd", "filesystem": true, "at": at})), Err("file.read_failed"));
    let query = strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"]);
    assert_eq!(host.calls.borrow().iter().filter(|argv| **argv == query).count(), 3, "one query before and one after the read, and one before the read that a link on the way fails");
    // An init that changed during the read fails it; a stopped instance fails before any open.
    *host.pids.borrow_mut() = vec![4242, 5151];
    assert_eq!(answer(&host, &json!({"path": "/run/key", "filesystem": true, "at": at})), Err("file.read_failed"));
    let mut stopped = Host::new();
    stopped.status = "Stopped";
    assert_eq!(answer(&stopped, &json!({"path": "/run", "filesystem": true, "at": at})), Err("file.read_failed"));
    // Refusals before any call.
    let host = Host::new();
    for input in [
        json!({"path": "/run", "filesystem": false}),
        json!({"path": "/run", "filesystem": null}),
        json!({"path": "/run", "filesystem": "yes"}),
        json!({"path": "/run", "filesystem": true, "content": {"offset": 0, "length": 1}}),
        json!({"path": "/run", "filesystem": true, "seal_to": recipient()}),
        json!({"path": "run", "filesystem": true}),
        json!({"path": "/run", "filesystem": true, "at": null}),
    ] {
        assert_eq!(answer(&host, &input), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(*host.calls.borrow(), Vec::<Vec<String>>::new());
}

fn nested() -> Value {
    json!({"instance": {"project": "default", "name": "nested-gateway"}, "socket_root": "/var/lib/incus/containers/p_copy/rootfs", "socket": "/var/lib/incus/unix.socket"})
}

#[test]
fn restart_at_nested_reads_the_inner_status_first_then_restarts_through_the_inner_exec_api() {
    let host = Host::new();
    let answer = unit_restart(&host, &json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": nested()}), Attempt::Fresh, &|_| Err("no note".to_owned()))
        .map(|answer| serde_json::from_str::<Value>(&answer).expect("JSON"));
    assert_eq!(answer, Ok(json!({"state": "restarted", "invocation_id": format!("{:032x}", 2), "active_enter_timestamp_monotonic": 200})));
    let where_ = strings(&["/var/lib/incus/containers/p_copy/rootfs", "/var/lib/incus/unix.socket", "default", "nested-gateway"]);
    let calls = host.calls.borrow();
    // The root opens once, and the status, the restart and the read-back all use it.
    assert_eq!(calls[0], strings(&["open", "/var/lib/incus/containers/p_copy/rootfs", "/var/lib/incus/unix.socket"]));
    assert_eq!(calls.iter().filter(|argv| argv[0] == "open").count(), 1);
    assert_eq!(calls[1], [strings(&["status"]), where_.clone()].concat());
    let verbs: Vec<&str> = calls[2..].iter().map(|argv| argv[10].as_str()).collect();
    assert_eq!(verbs, ["show", "restart", "show"]);
    assert!(calls[2..].iter().all(|argv| argv[..5] == [strings(&["exec"]), where_.clone()].concat()[..]));
    assert_eq!(calls[3][9..], strings(&["/usr/bin/systemctl", "restart", "--no-block", "--", "gateway-serve.service"])[..]);
    drop(calls);
    // An instance the inner Incus does not run, or does not have, fails before any exec.
    for status in [Some("Stopped"), None] {
        let mut host = Host::new();
        host.nested_status = status;
        let failure = unit_restart(&host, &json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": nested()}), Attempt::Fresh, &|_| Err("no note".to_owned()));
        assert_eq!(failure.map_err(|failure| failure.code), Err("unit.restart_failed"), "{status:?}");
        assert_eq!(host.calls.borrow().len(), 2, "only the open and the status: {status:?}");
    }
}

#[test]
fn restart_at_nested_refuses_orders_outside_its_shape_before_any_call() {
    let host = Host::new();
    let with = |field: &str, value: Value| {
        let mut at = nested();
        at[field] = value;
        json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": at})
    };
    for input in [
        with("socket_root", json!("relative/root")),
        with("socket_root", json!("/var/lib/incus/containers/../../../etc")),
        with("socket_root", json!("/var/lib/./incus")),
        with("socket_root", json!("/var//lib")),
        with("socket_root", json!(format!("/{}", "r".repeat(256)))),
        with("socket", json!("/var/lib/incus/../unix.socket")),
        with("socket", json!("/var/lib/incus/unix.socket/")),
        with("socket_root", json!(null)),
        with("socket", json!("unix.socket")),
        with("socket", json!(null)),
        with("instance", json!({"project": "default", "name": "nested_gateway"})),
        with("instance", json!(["default", "nested-gateway"])),
        with("user", json!("root")),
        json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": {"socket_root": "/r", "socket": "/s"}}),
        json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": nested(), "parity": true, "enabled": true, "expect_invocation": "", "call_ms": 1000, "polls": 1, "poll_ms": 1000}),
        json!({"unit": "-x.service", "budget_ms": 10_000, "at": nested()}),
    ] {
        let failure = unit_restart(&host, &input, Attempt::Fresh, &|_| Err("no note".to_owned()));
        assert_eq!(failure.map_err(|failure| failure.code), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(*host.calls.borrow(), Vec::<Vec<String>>::new());
}

#[test]
fn file_read_filesystem_at_refuses_a_machine_that_is_not_a_container_with_its_own_mount_namespace() {
    let at = json!({"instance": {"project": "copies", "name": "copy-1"}});
    // A virtual machine's state names the Node's QEMU process: refused before any pid is read or root opened.
    let mut vm = Host::new();
    vm.kind = "virtual-machine";
    vm.write("/proc/4242/root/run/key", b"k");
    assert_eq!(answer(&vm, &json!({"path": "/run", "filesystem": true, "at": at})), Err("file.read_failed"));
    assert_eq!(vm.calls.borrow().len(), 1, "only the instance query: {:?}", vm.calls.borrow());
    // An init in the executor's own mount namespace is refused.
    let shared = Host::new();
    shared.write("/proc/4242/root/run/key", b"k");
    std::fs::remove_file(shared.path("/proc/4242/ns/mnt")).expect("rm");
    std::fs::hard_link(shared.path("/proc/self/ns/mnt"), shared.path("/proc/4242/ns/mnt")).expect("the same namespace");
    assert_eq!(answer(&shared, &json!({"path": "/run", "filesystem": true, "at": at})), Err("file.read_failed"));
}

#[test]
fn file_read_filesystem_never_reports_through_a_final_link() {
    let host = Host::new();
    host.write("/proc/4242/root/var/dir/x", b"x");
    std::fs::create_dir_all(host.path("/proc/4242/root/run")).expect("run");
    std::os::unix::fs::symlink("/var/dir", host.path("/proc/4242/root/run/key")).expect("a link");
    let at = json!({"instance": {"project": "copies", "name": "copy-1"}});
    assert_eq!(answer(&host, &json!({"path": "/run/key", "filesystem": true, "at": at})), Ok(r#"{"state":"present","type":"symlink"}"#.to_owned()));
    host.write("/var/dir/x", b"x");
    std::os::unix::fs::symlink("/var/dir", host.path("/var/link")).expect("a link");
    assert_eq!(answer(&host, &json!({"path": "/var/link", "filesystem": true})), Ok(r#"{"state":"present","type":"symlink"}"#.to_owned()));
    // A component over 255 bytes is refused before any I/O.
    let long = format!("/run/{}", "k".repeat(256));
    assert_eq!(answer(&host, &json!({"path": long, "filesystem": true, "at": at})), Err("host.input_invalid"));
    assert_eq!(answer(&host, &json!({"path": long, "content": {"offset": 0, "length": 8}, "seal_to": recipient()})), Err("host.input_invalid"));
}

#[test]
fn restart_at_nested_fails_a_root_the_inner_incus_cannot_open() {
    struct Closed(Host);
    impl System for Closed {
        fn root(&self) -> &Path {
            self.0.root()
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
    // The production opener: a root that is a link is not followed, and a missing root fails, before any request.
    let closed = Closed(Host::new());
    let real = closed.0.root.path().join("real");
    std::fs::create_dir_all(&real).expect("real");
    std::os::unix::fs::symlink(&real, closed.0.root.path().join("linked")).expect("a link");
    for root in [closed.0.root.path().join("linked"), closed.0.root.path().join("missing")] {
        let mut at = nested();
        at["socket_root"] = json!(root.to_str().expect("utf-8"));
        let failure = unit_restart(&closed, &json!({"unit": "gateway-serve.service", "budget_ms": 2000, "at": at}), Attempt::Fresh, &|_| Err("no note".to_owned()));
        assert_eq!(failure.map_err(|failure| failure.code), Err("unit.restart_failed"), "{root:?}");
    }
}

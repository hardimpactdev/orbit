//! `file.read` with `filesystem` and `seal_to`, and `systemd.unit.restart` with a nested `at`.

use std::cell::RefCell;
use std::path::Path;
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
    invocation: RefCell<u32>,
    calls: RefCell<Vec<Vec<String>>>,
    clock: RefCell<Instant>,
}

impl Host {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            pids: RefCell::new(vec![4242]),
            status: "Running",
            nested_status: Some("Running"),
            invocation: RefCell::new(1),
            calls: RefCell::default(),
            clock: RefCell::new(Instant::now()),
        }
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

    fn nested_status(&self, socket_root: &str, socket: &str, project: &str, name: &str, _limit: Duration) -> Result<Option<String>, String> {
        self.calls.borrow_mut().push(strings(&["status", socket_root, socket, project, name]));
        Ok(self.nested_status.map(str::to_owned))
    }

    fn nested_exec(&self, socket_root: &str, socket: &str, project: &str, name: &str, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push([strings(&["exec", socket_root, socket, project, name]), argv.to_vec()].concat());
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

fn recipient() -> String {
    STANDARD.encode(secret().public_key().as_bytes())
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
    #[allow(clippy::cast_sign_loss, clippy::unnecessary_cast)]
    let magic = rustix::fs::statfs(path).expect("statfs").f_type as u64;
    magic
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

#[test]
fn file_read_filesystem_answers_the_type_of_the_file_system_that_holds_the_path() {
    let host = Host::new();
    host.write("/run/key/club", b"k");
    let expected = named(magic(host.root.path()));
    assert_eq!(answer(&host, &json!({"path": "/run/key", "filesystem": true})), Ok(format!(r#"{{"state":"present","filesystem":"{expected}"}}"#)));
    assert_eq!(answer(&host, &json!({"path": "/run/missing", "filesystem": true})), Ok(json!({"state": "absent"}).to_string()));
    // A tmpfs on this host answers `tmpfs`, by its own magic number.
    if Path::new("/dev/shm").is_dir() && magic(Path::new("/dev/shm")) == 0x0102_1994 {
        struct Real(Host);
        let real = Real(Host::new());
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
    // A link that climbs out stays inside the root: the Node's `/etc` is not reached, so nothing is there.
    assert_eq!(answer(&host, &json!({"path": "/run/up/passwd", "filesystem": true, "at": at})), Ok(json!({"state": "absent"}).to_string()));
    let query = strings(&["/usr/bin/incus", "query", "/1.0/instances/copy-1/state?project=copies"]);
    assert_eq!(host.calls.borrow().iter().filter(|argv| **argv == query).count(), 4, "one query before and one after each read");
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
    assert!(host.calls.borrow().is_empty());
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
    assert_eq!(calls[0], [strings(&["status"]), where_.clone()].concat());
    let verbs: Vec<&str> = calls[1..].iter().map(|argv| argv[10].as_str()).collect();
    assert_eq!(verbs, ["show", "restart", "show"]);
    assert!(calls[1..].iter().all(|argv| argv[..5] == [strings(&["exec"]), where_.clone()].concat()[..]));
    assert_eq!(calls[2][9..], strings(&["/usr/bin/systemctl", "restart", "--no-block", "--", "gateway-serve.service"])[..]);
    drop(calls);
    // An instance the inner Incus does not run, or does not have, fails before any exec.
    for status in [Some("Stopped"), None] {
        let mut host = Host::new();
        host.nested_status = status;
        let failure = unit_restart(&host, &json!({"unit": "gateway-serve.service", "budget_ms": 10_000, "at": nested()}), Attempt::Fresh, &|_| Err("no note".to_owned()));
        assert_eq!(failure.map_err(|failure| failure.code), Err("unit.restart_failed"), "{status:?}");
        assert_eq!(host.calls.borrow().len(), 1, "{status:?}");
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
    assert!(host.calls.borrow().is_empty());
}

//! [`Inner`] against a fake inner Incus: a unix socket under a scratch root that answers scripted replies in order and records
//! each request's method and path.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::*;

const OP: &str = "b240ca8b-5746-4537-9df5-938918c82257";

enum Reply {
    Json(u16, Value),
    Raw(u16, &'static str),
}

struct Fake {
    root: tempfile::TempDir,
    seen: Arc<Mutex<Vec<String>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl Fake {
    fn new(replies: Vec<Reply>) -> Self {
        let root = tempfile::tempdir().expect("a root");
        std::fs::create_dir_all(root.path().join("var/lib/incus")).expect("folders");
        let listener =
            UnixListener::bind(root.path().join("var/lib/incus/unix.socket")).expect("a socket");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let sent = Arc::clone(&bodies);
        thread::spawn(move || {
            for reply in replies {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("a request line");
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).expect("a header");
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:")
                    {
                        length = value.trim().parse().expect("a length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("a body");
                sent.lock()
                    .expect("the bodies")
                    .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let mut parts = line.split_whitespace();
                log.lock().expect("the log").push(format!(
                    "{} {}",
                    parts.next().unwrap_or(""),
                    parts.next().unwrap_or("")
                ));
                let mut stream = stream;
                let (status, text) = match reply {
                    Reply::Json(status, value) => (status, value.to_string()),
                    Reply::Raw(status, text) => (status, text.to_owned()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{text}",
                    text.len()
                );
            }
        });
        Self { root, seen, bodies }
    }

    fn inner(&self) -> Inner {
        Inner::open(
            self.root.path().to_str().expect("utf-8"),
            "/var/lib/incus/unix.socket",
        )
        .expect("the root opens")
    }

    /// The node's own Incus at the fake's socket.
    fn node(&self) -> Inner {
        Inner::node(Some(
            self.root
                .path()
                .join("var/lib/incus/unix.socket")
                .to_str()
                .expect("utf-8"),
        ))
        .expect("a plain socket")
    }

    fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().expect("the bodies").clone()
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("the log").clone()
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

fn log(stream: &str) -> String {
    format!("/1.0/instances/gw/logs/exec-output/exec_{OP}.{stream}")
}

fn started() -> Reply {
    Reply::Json(
        202,
        json!({"type": "async", "status_code": 100, "operation": format!("/1.0/operations/{OP}")}),
    )
}

fn finished(stdout: &str, stderr: &str, code: i64) -> Reply {
    Reply::Json(
        200,
        json!({"type": "sync", "metadata": {"status_code": 200, "metadata": {"return": code, "output": {"1": stdout, "2": stderr}}}}),
    )
}

fn deleted() -> Reply {
    Reply::Json(200, json!({"type": "sync", "metadata": {}}))
}

fn argv() -> Vec<String> {
    vec!["/usr/bin/systemctl".to_owned(), "show".to_owned()]
}

#[test]
fn exec_posts_waits_reads_both_records_named_after_the_operation_and_deletes_both() {
    let fake = Fake::new(vec![
        started(),
        finished(&log("stdout"), &log("stderr"), 0),
        Reply::Raw(200, "LoadState=loaded\n"),
        Reply::Raw(200, ""),
        deleted(),
        deleted(),
    ]);
    let executed = fake
        .inner()
        .exec("a:b", "gw", &argv(), deadline())
        .expect("an answer");
    assert_eq!(
        (
            executed.code,
            executed.stdout.as_slice(),
            executed.stderr.as_slice()
        ),
        (0, &b"LoadState=loaded\n"[..], &b""[..])
    );
    assert_eq!(
        fake.seen(),
        [
            "POST /1.0/instances/gw/exec?project=a%3Ab".to_owned(),
            format!("GET /1.0/operations/{OP}/wait?timeout=4"),
            format!("GET {}?project=a%3Ab", log("stdout")),
            format!("GET {}?project=a%3Ab", log("stderr")),
            format!("DELETE {}?project=a%3Ab", log("stdout")),
            format!("DELETE {}?project=a%3Ab", log("stderr")),
        ]
    );
}

#[test]
fn exec_reads_no_record_named_other_than_after_its_operation_and_still_deletes_its_own() {
    for named in [
        "/1.0/instances/gw/logs/exec-output/exec_00000000-0000-0000-0000-000000000000.stdout"
            .to_owned(),
        format!("/1.0/instances/gw/logs/exec-output/../exec_{OP}.stdout"),
        "/1.0/instances/gw/logs/lxc.log".to_owned(),
    ] {
        let fake = Fake::new(vec![
            started(),
            finished(&named, &log("stderr"), 0),
            deleted(),
            deleted(),
        ]);
        assert_eq!(
            fake.inner()
                .exec("p", "gw", &argv(), deadline())
                .map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{named}"
        );
        let seen = fake.seen();
        assert!(
            !seen
                .iter()
                .any(|request| request.starts_with("GET /1.0/instances")),
            "{seen:?}"
        );
        assert_eq!(
            seen[2..],
            [
                format!("DELETE {}?project=p", log("stdout")),
                format!("DELETE {}?project=p", log("stderr"))
            ],
            "{named}"
        );
    }
}

#[test]
fn exec_fails_when_a_deletion_or_a_read_fails_and_attempts_every_cleanup() {
    // Both deletions answer HTTP 500: the exec fails, though the command ran.
    let refused = || {
        Reply::Json(
            500,
            json!({"type": "error", "error_code": 500, "error": "no"}),
        )
    };
    let fake = Fake::new(vec![
        started(),
        finished(&log("stdout"), &log("stderr"), 0),
        Reply::Raw(200, "x"),
        Reply::Raw(200, ""),
        refused(),
        refused(),
    ]);
    assert_eq!(
        fake.inner()
            .exec("p", "gw", &argv(), deadline())
            .map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
    assert_eq!(fake.seen().len(), 6);
    // A failed stdout read still reads stderr and deletes both records.
    let fake = Fake::new(vec![
        started(),
        finished(&log("stdout"), &log("stderr"), 0),
        Reply::Raw(404, "gone"),
        Reply::Raw(200, ""),
        deleted(),
        deleted(),
    ]);
    assert_eq!(
        fake.inner()
            .exec("p", "gw", &argv(), deadline())
            .map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
    let seen = fake.seen();
    assert_eq!(
        seen[4..],
        [
            format!("DELETE {}?project=p", log("stdout")),
            format!("DELETE {}?project=p", log("stderr"))
        ]
    );
    // An exec Incus refuses fails before any wait.
    let fake = Fake::new(vec![refused()]);
    assert_eq!(
        fake.inner()
            .exec("p", "gw", &argv(), deadline())
            .map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
    assert_eq!(fake.seen().len(), 1);
}

#[test]
fn status_answers_the_instance_status_or_none_with_the_project_encoded() {
    let fake = Fake::new(vec![
        Reply::Json(
            200,
            json!({"type": "sync", "metadata": {"status": "Running"}}),
        ),
        Reply::Json(
            404,
            json!({"type": "error", "error_code": 404, "error": "not found"}),
        ),
    ]);
    let inner = fake.inner();
    assert_eq!(
        inner
            .status("my project", "gw", deadline())
            .map_err(|failure| failure.code),
        Ok(Some("Running".to_owned()))
    );
    assert_eq!(
        inner
            .status("p", "gw", deadline())
            .map_err(|failure| failure.code),
        Ok(None)
    );
    assert_eq!(
        fake.seen(),
        [
            "GET /1.0/instances/gw?project=my%20project",
            "GET /1.0/instances/gw?project=p"
        ]
    );
}

#[test]
fn the_root_and_the_socket_are_plain_and_never_followed_through_a_final_link() {
    let fake = Fake::new(vec![]);
    let root = fake.root.path().to_str().expect("utf-8").to_owned();
    for (socket_root, socket) in [
        (
            format!("{root}/.."),
            "/var/lib/incus/unix.socket".to_owned(),
        ),
        (
            format!("{root}/./x"),
            "/var/lib/incus/unix.socket".to_owned(),
        ),
        (
            root.clone(),
            "/var/lib/incus/../incus/unix.socket".to_owned(),
        ),
        (root.clone(), "var/lib/incus/unix.socket".to_owned()),
        (root.clone(), format!("/{}", "s".repeat(256))),
    ] {
        assert_eq!(
            Inner::open(&socket_root, &socket)
                .map(drop)
                .map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{socket_root} {socket}"
        );
    }
    // A root that is a link does not open; a socket path that is a link is refused at the connect.
    std::os::unix::fs::symlink(fake.root.path(), fake.root.path().join("linked")).expect("a link");
    assert_eq!(
        Inner::open(&format!("{root}/linked"), "/var/lib/incus/unix.socket")
            .map(drop)
            .map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
    std::os::unix::fs::symlink(
        "/var/lib/incus/unix.socket",
        fake.root.path().join("var/lib/incus/linked.socket"),
    )
    .expect("a link");
    let inner = Inner::open(&root, "/var/lib/incus/linked.socket").expect("the root opens");
    assert_eq!(
        inner
            .status("p", "gw", deadline())
            .map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
    assert_eq!(fake.seen(), Vec::<String>::new());
}

#[test]
fn exec_as_runs_in_the_session_folder_as_its_ids_with_only_its_environment() {
    let fake = Fake::new(vec![
        started(),
        finished(&log("stdout"), &log("stderr"), 0),
        Reply::Raw(200, "ok\n"),
        Reply::Raw(200, ""),
        deleted(),
        deleted(),
    ]);
    let session = Session {
        cwd: Some("/srv/workspace"),
        uid: Some(2750),
        gid: Some(2750),
        environment: &[("HOME", "/home/agent"), ("USER", "agent")],
    };
    let executed = fake
        .node()
        .exec_as("p", "gw", &argv(), &session, deadline())
        .expect("an answer");
    assert_eq!(
        (executed.code, executed.stdout.as_slice()),
        (0, &b"ok\n"[..])
    );
    let body = &fake.bodies()[0];
    assert_eq!(body["cwd"], "/srv/workspace");
    assert_eq!(
        (body["user"].as_u64(), body["group"].as_u64()),
        (Some(2750), Some(2750))
    );
    assert_eq!(
        body["environment"],
        json!({"HOME": "/home/agent", "USER": "agent"})
    );
    assert_eq!(body["command"], json!(argv()));
}

#[test]
fn exec_without_a_session_sends_an_empty_environment_and_no_folder_or_ids() {
    let fake = Fake::new(vec![
        started(),
        finished(&log("stdout"), &log("stderr"), 0),
        Reply::Raw(200, ""),
        Reply::Raw(200, ""),
        deleted(),
        deleted(),
    ]);
    fake.node()
        .exec("p", "gw", &argv(), deadline())
        .expect("an answer");
    let body = &fake.bodies()[0];
    assert_eq!(body["environment"], json!({}));
    assert!(body.get("cwd").is_none() && body.get("user").is_none() && body.get("group").is_none());
}

#[test]
fn exec_as_refuses_a_relative_folder_or_a_bad_variable_before_any_request() {
    let fake = Fake::new(vec![]);
    for session in [
        Session {
            cwd: Some("srv"),
            ..Session::default()
        },
        Session {
            cwd: Some("/srv/../etc"),
            ..Session::default()
        },
        Session {
            environment: &[("A=B", "c")],
            ..Session::default()
        },
        Session {
            environment: &[("", "c")],
            ..Session::default()
        },
    ] {
        assert_eq!(
            fake.node()
                .exec_as("p", "gw", &argv(), &session, deadline())
                .map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{session:?}"
        );
    }
    assert_eq!(fake.seen(), Vec::<String>::new());
}

#[test]
fn address_answers_the_first_ipv4_address_of_the_interface_or_none() {
    let state = |addresses: Value| {
        Reply::Json(
            200,
            json!({"type": "sync", "metadata": {"network": {"eth0": {"addresses": addresses}}}}),
        )
    };
    let fake = Fake::new(vec![
        state(
            json!([{"family": "inet6", "address": "fd42::1"}, {"family": "inet", "address": "10.253.0.7"}]),
        ),
        state(json!([{"family": "inet6", "address": "fd42::1"}])),
        Reply::Json(
            404,
            json!({"type": "error", "error_code": 404, "error": "not found"}),
        ),
    ]);
    let node = fake.node();
    assert_eq!(
        node.address("p", "c1", "eth0", deadline()),
        Ok(Some("10.253.0.7".to_owned()))
    );
    assert_eq!(node.address("p", "c1", "eth0", deadline()), Ok(None));
    assert_eq!(
        node.address("p", "c1", "eth0", deadline())
            .map_err(|failure| failure.code),
        Err("incus.instance_missing")
    );
    assert_eq!(fake.seen()[0], "GET /1.0/instances/c1/state?project=p");
}

#[test]
fn network_address_reads_the_bridge_in_the_default_project() {
    let fake = Fake::new(vec![
        Reply::Json(
            200,
            json!({"type": "sync", "metadata": {"config": {"ipv4.address": "10.253.0.1/24"}}}),
        ),
        Reply::Json(
            200,
            json!({"type": "sync", "metadata": {"config": {"ipv4.address": "none"}}}),
        ),
        Reply::Json(
            404,
            json!({"type": "error", "error_code": 404, "error": "not found"}),
        ),
    ]);
    let node = fake.node();
    assert_eq!(
        node.network_address("orbitinst0", deadline()),
        Ok(Some("10.253.0.1/24".to_owned()))
    );
    assert_eq!(node.network_address("orbitinst0", deadline()), Ok(None));
    assert_eq!(node.network_address("orbitinst0", deadline()), Ok(None));
    assert_eq!(
        fake.seen()[0],
        "GET /1.0/networks/orbitinst0?project=default"
    );
    assert_eq!(
        node.network_address("a/b", deadline())
            .map_err(|failure| failure.code),
        Err("incus.input_invalid")
    );
}

#[test]
fn list_dir_and_delete_file_reach_stopped_or_running_container_files() {
    let fake = Fake::new(vec![
        Reply::Json(
            200,
            json!({"type": "sync", "metadata": ["orbit-schedule-a.timer", "apt-daily.timer"]}),
        ),
        Reply::Json(
            404,
            json!({"type": "error", "error_code": 404, "error": "not found"}),
        ),
        Reply::Raw(200, "not a directory"),
        deleted(),
        Reply::Json(
            404,
            json!({"type": "error", "error_code": 404, "error": "not found"}),
        ),
    ]);
    let node = fake.node();
    assert_eq!(
        node.list_dir(
            "orbit-instances",
            "instance-2",
            "/etc/systemd/system/timers.target.wants",
            deadline()
        ),
        Ok(Some(vec![
            "orbit-schedule-a.timer".to_owned(),
            "apt-daily.timer".to_owned()
        ]))
    );
    assert_eq!(
        node.list_dir(
            "orbit-instances",
            "instance-2",
            "/etc/orbit/schedules",
            deadline()
        ),
        Ok(None)
    );
    assert_eq!(
        node.list_dir(
            "orbit-instances",
            "instance-2",
            "/etc/machine-id",
            deadline()
        )
        .map_err(|f| f.code),
        Err("incus.api_failed")
    );
    assert_eq!(
        node.delete_file(
            "orbit-instances",
            "instance-2",
            "/etc/systemd/system/timers.target.wants/orbit-schedule-a.timer",
            deadline()
        ),
        Ok(true)
    );
    assert_eq!(
        node.delete_file(
            "orbit-instances",
            "instance-2",
            "/etc/systemd/system/timers.target.wants/gone.timer",
            deadline()
        ),
        Ok(false)
    );
    assert_eq!(
        fake.seen()[0],
        "GET /1.0/instances/instance-2/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Ftimers.target.wants"
    );
    assert_eq!(
        fake.seen()[3],
        "DELETE /1.0/instances/instance-2/files?project=orbit-instances&path=%2Fetc%2Fsystemd%2Fsystem%2Ftimers.target.wants%2Forbit-schedule-a.timer"
    );
    assert_eq!(
        node.list_dir("orbit-instances", "instance-2", "relative/path", deadline())
            .map_err(|f| f.code),
        Err("incus.input_invalid")
    );
    assert_eq!(
        node.delete_file("orbit-instances", "instance-2", "/etc/../etc/a", deadline())
            .map_err(|f| f.code),
        Err("incus.input_invalid")
    );
}

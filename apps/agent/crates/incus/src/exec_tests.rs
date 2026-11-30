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
}

impl Fake {
    fn new(replies: Vec<Reply>) -> Self {
        let root = tempfile::tempdir().expect("a root");
        std::fs::create_dir_all(root.path().join("var/lib/incus")).expect("folders");
        let listener = UnixListener::bind(root.path().join("var/lib/incus/unix.socket")).expect("a socket");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for reply in replies {
                let Ok((stream, _)) = listener.accept() else { return };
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
                    if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().expect("a length");
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("a body");
                let mut parts = line.split_whitespace();
                log.lock().expect("the log").push(format!("{} {}", parts.next().unwrap_or(""), parts.next().unwrap_or("")));
                let mut stream = stream;
                let (status, text) = match reply {
                    Reply::Json(status, value) => (status, value.to_string()),
                    Reply::Raw(status, text) => (status, text.to_owned()),
                };
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n{text}", text.len());
            }
        });
        Self { root, seen }
    }

    fn inner(&self) -> Inner {
        Inner::open(self.root.path().to_str().expect("utf-8"), "/var/lib/incus/unix.socket").expect("the root opens")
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
    Reply::Json(202, json!({"type": "async", "status_code": 100, "operation": format!("/1.0/operations/{OP}")}))
}

fn finished(stdout: &str, stderr: &str, code: i64) -> Reply {
    Reply::Json(200, json!({"type": "sync", "metadata": {"status_code": 200, "metadata": {"return": code, "output": {"1": stdout, "2": stderr}}}}))
}

fn deleted() -> Reply {
    Reply::Json(200, json!({"type": "sync", "metadata": {}}))
}

fn argv() -> Vec<String> {
    vec!["/usr/bin/systemctl".to_owned(), "show".to_owned()]
}

#[test]
fn exec_posts_waits_reads_both_records_named_after_the_operation_and_deletes_both() {
    let fake = Fake::new(vec![started(), finished(&log("stdout"), &log("stderr"), 0), Reply::Raw(200, "LoadState=loaded\n"), Reply::Raw(200, ""), deleted(), deleted()]);
    let executed = fake.inner().exec("a:b", "gw", &argv(), deadline()).expect("an answer");
    assert_eq!((executed.code, executed.stdout.as_slice(), executed.stderr.as_slice()), (0, &b"LoadState=loaded\n"[..], &b""[..]));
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
        "/1.0/instances/gw/logs/exec-output/exec_00000000-0000-0000-0000-000000000000.stdout".to_owned(),
        format!("/1.0/instances/gw/logs/exec-output/../exec_{OP}.stdout"),
        "/1.0/instances/gw/logs/lxc.log".to_owned(),
    ] {
        let fake = Fake::new(vec![started(), finished(&named, &log("stderr"), 0), deleted(), deleted()]);
        assert_eq!(fake.inner().exec("p", "gw", &argv(), deadline()).map_err(|failure| failure.code), Err("incus.api_failed"), "{named}");
        let seen = fake.seen();
        assert!(!seen.iter().any(|request| request.starts_with("GET /1.0/instances")), "{seen:?}");
        assert_eq!(seen[2..], [format!("DELETE {}?project=p", log("stdout")), format!("DELETE {}?project=p", log("stderr"))], "{named}");
    }
}

#[test]
fn exec_fails_when_a_deletion_or_a_read_fails_and_attempts_every_cleanup() {
    // Both deletions answer HTTP 500: the exec fails, though the command ran.
    let refused = || Reply::Json(500, json!({"type": "error", "error_code": 500, "error": "no"}));
    let fake = Fake::new(vec![started(), finished(&log("stdout"), &log("stderr"), 0), Reply::Raw(200, "x"), Reply::Raw(200, ""), refused(), refused()]);
    assert_eq!(fake.inner().exec("p", "gw", &argv(), deadline()).map_err(|failure| failure.code), Err("incus.api_failed"));
    assert_eq!(fake.seen().len(), 6);
    // A failed stdout read still reads stderr and deletes both records.
    let fake = Fake::new(vec![started(), finished(&log("stdout"), &log("stderr"), 0), Reply::Raw(404, "gone"), Reply::Raw(200, ""), deleted(), deleted()]);
    assert_eq!(fake.inner().exec("p", "gw", &argv(), deadline()).map_err(|failure| failure.code), Err("incus.api_failed"));
    let seen = fake.seen();
    assert_eq!(seen[4..], [format!("DELETE {}?project=p", log("stdout")), format!("DELETE {}?project=p", log("stderr"))]);
    // An exec Incus refuses fails before any wait.
    let fake = Fake::new(vec![refused()]);
    assert_eq!(fake.inner().exec("p", "gw", &argv(), deadline()).map_err(|failure| failure.code), Err("incus.api_failed"));
    assert_eq!(fake.seen().len(), 1);
}

#[test]
fn status_answers_the_instance_status_or_none_with_the_project_encoded() {
    let fake = Fake::new(vec![Reply::Json(200, json!({"type": "sync", "metadata": {"status": "Running"}})), Reply::Json(404, json!({"type": "error", "error_code": 404, "error": "not found"}))]);
    let inner = fake.inner();
    assert_eq!(inner.status("my project", "gw", deadline()).map_err(|failure| failure.code), Ok(Some("Running".to_owned())));
    assert_eq!(inner.status("p", "gw", deadline()).map_err(|failure| failure.code), Ok(None));
    assert_eq!(fake.seen(), ["GET /1.0/instances/gw?project=my%20project", "GET /1.0/instances/gw?project=p"]);
}

#[test]
fn the_root_and_the_socket_are_plain_and_never_followed_through_a_final_link() {
    let fake = Fake::new(vec![]);
    let root = fake.root.path().to_str().expect("utf-8").to_owned();
    for (socket_root, socket) in [
        (format!("{root}/.."), "/var/lib/incus/unix.socket".to_owned()),
        (format!("{root}/./x"), "/var/lib/incus/unix.socket".to_owned()),
        (root.clone(), "/var/lib/incus/../incus/unix.socket".to_owned()),
        (root.clone(), "var/lib/incus/unix.socket".to_owned()),
        (root.clone(), format!("/{}", "s".repeat(256))),
    ] {
        assert_eq!(Inner::open(&socket_root, &socket).map(drop).map_err(|failure| failure.code), Err("incus.input_invalid"), "{socket_root} {socket}");
    }
    // A root that is a link does not open; a socket path that is a link is refused at the connect.
    std::os::unix::fs::symlink(fake.root.path(), fake.root.path().join("linked")).expect("a link");
    assert_eq!(Inner::open(&format!("{root}/linked"), "/var/lib/incus/unix.socket").map(drop).map_err(|failure| failure.code), Err("incus.api_failed"));
    std::os::unix::fs::symlink("/var/lib/incus/unix.socket", fake.root.path().join("var/lib/incus/linked.socket")).expect("a link");
    let inner = Inner::open(&root, "/var/lib/incus/linked.socket").expect("the root opens");
    assert_eq!(inner.status("p", "gw", deadline()).map_err(|failure| failure.code), Err("incus.api_failed"));
    assert_eq!(fake.seen(), Vec::<String>::new());
}

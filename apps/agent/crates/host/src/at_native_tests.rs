//! The guest lookup reads the Node's own Incus through its REST API over the unix socket, with no process: a System whose
//! every command method fails proves no `incus query` (or `timeout`) runs, and a small Incus on a scratch socket answers.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::at::At;
use crate::{strings, Exit, System};

/// A one-thread Incus on a scratch socket: each `GET <path>` answers the document stored for that exact path, else 404.
struct Server {
    socket: PathBuf,
    _dir: tempfile::TempDir,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start(documents: Vec<(String, Value)>) -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("unix.socket");
        let listener = UnixListener::bind(&socket).expect("bind");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).map_or(true, |read| read == 0) || header == "\r\n" {
                        break;
                    }
                }
                let path = line.split_whitespace().nth(1).unwrap_or_default().to_owned();
                log.lock().expect("log").push(path.clone());
                let (status, body) = match documents.iter().find(|(known, _)| *known == path) {
                    Some((_, metadata)) => ("200 OK", json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": metadata})),
                    None => ("404 Not Found", json!({"type": "error", "error": "Instance not found", "error_code": 404})),
                };
                let body = body.to_string();
                let _ = write!(stream, "HTTP/1.0 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            }
        });
        Self { socket, _dir: dir, seen }
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("log").clone()
    }
}

/// A Node whose own Incus is the scratch server, and on which no command may run.
struct NoProcess<'a>(&'a Server);

impl System for NoProcess<'_> {
    fn root(&self) -> &std::path::Path {
        std::path::Path::new("/")
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        std::boxed::Box::new(orbit_executor_incus::Local::at(self.0.socket.to_str().expect("utf-8 socket path")))
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn run_for(&self, _limit: Duration, argv: &[String]) -> Result<Exit, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn exec_bounded(&self, _seconds: u32, argv: &[String], _limit: usize) -> Result<Exit, String> {
        Err(format!("a process ran: {argv:?}"))
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }
}

const STATE: &str = "/1.0/instances/copy-1/state?project=my%20copies";

fn running() -> Value {
    json!({"status": "Running", "status_code": 103, "pid": 4242})
}

#[test]
fn every_guest_query_shape_reads_the_rest_api_and_starts_no_process() {
    let server = Server::start(vec![
        ("/1.0".to_owned(), json!({"environment": {"server_clustered": false, "server_name": "node"}})),
        ("/1.0/instances/copy-1?project=my%20copies".to_owned(), json!({"type": "container", "location": "none"})),
        (STATE.to_owned(), running()),
        ("/1.0/instances/copy-1/files?project=my%20copies&path=%2Fsrv%2Fapp".to_owned(), json!(["a", "b"])),
    ]);
    let system = NoProcess(&server);
    let at = At::named("my copies", "copy-1");
    let limit = Duration::from_secs(5);
    // The three argv shapes the lookup and its callers name, with and without the CLI's `local:` remote.
    let state: Value = serde_json::from_str(&At::query_local(&system, limit, &at.state()).expect("state")).expect("json");
    assert_eq!(state, running());
    let info: Value = serde_json::from_str(&At::query_local(&system, limit, &at.info()).expect("info")).expect("json");
    assert_eq!(info["type"], "container");
    let own: Value = serde_json::from_str(&At::query_local(&system, limit, &At::server()).expect("server")).expect("json");
    assert_eq!(own["environment"]["server_clustered"], false);
    let local = strings(&["/usr/bin/incus", "query", &format!("local:{STATE}")]);
    assert!(At::query_local(&system, limit, &local).is_ok(), "a local: remote is this Node's Incus");
    at.running(&At::query_local(&system, limit, &at.state()).expect("state")).expect("running");
    assert_eq!(at.names(&system, "/srv/app").expect("names"), ["a", "b"]);
    assert_eq!(
        server.seen(),
        [STATE, "/1.0/instances/copy-1?project=my%20copies", "/1.0", STATE, STATE,
            "/1.0/instances/copy-1/files?project=my%20copies&path=%2Fsrv%2Fapp"],
        "each query is one request, with the project and path percent-encoded as the CLI sent them"
    );
}

#[test]
fn an_instance_incus_does_not_know_or_a_stopped_one_fails_as_the_cli_did() {
    let server = Server::start(vec![(STATE.to_owned(), json!({"status": "Stopped", "status_code": 102, "pid": 0}))]);
    let system = NoProcess(&server);
    let limit = Duration::from_secs(5);
    let missing = At::named("my copies", "copy-2");
    assert!(At::query_local(&system, limit, &missing.state()).is_err(), "a 404 is an error, as the CLI's non-zero exit was");
    let stopped = At::named("my copies", "copy-1");
    let state = At::query_local(&system, limit, &stopped.state()).expect("state");
    assert!(stopped.running(&state).is_err(), "a stopped instance is refused");
    assert!(stopped.names(&system, "/srv/app").is_err());
}

#[test]
fn a_query_argv_outside_the_lookup_shape_is_refused_before_any_request() {
    let server = Server::start(vec![]);
    let system = NoProcess(&server);
    let limit = Duration::from_secs(5);
    for argv in [
        strings(&["/usr/bin/incus", "query"]),
        strings(&["/usr/bin/incus", "exec", "/1.0"]),
        strings(&["/usr/bin/incus", "query", "/2.0/instances"]),
        strings(&["/usr/bin/incus", "query", "/1.0/instances/a b"]),
        strings(&["/usr/bin/incus", "query", "/1.0", "--extra"]),
    ] {
        assert!(At::query_local(&system, limit, &argv).is_err(), "{argv:?}");
    }
    assert!(server.seen().is_empty(), "nothing reached Incus: {:?}", server.seen());
}

#[test]
fn a_silent_incus_fails_the_query_within_its_limit() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let socket = dir.path().join("unix.socket");
    let listener = UnixListener::bind(&socket).expect("bind");
    let held = std::thread::spawn(move || {
        let accepted = listener.accept();
        std::thread::sleep(Duration::from_secs(3));
        drop(accepted);
    });
    let system = Silent(socket);
    let started = std::time::Instant::now();
    let at = At::named("copies", "copy-1");
    assert!(At::query_local(&system, Duration::from_millis(500), &at.state()).is_err());
    assert!(started.elapsed() < Duration::from_secs(2), "the limit bounds the wait: {:?}", started.elapsed());
    held.join().expect("server thread");
}

/// A Node whose own Incus accepts and never answers.
struct Silent(PathBuf);

impl System for Silent {
    fn root(&self) -> &std::path::Path { std::path::Path::new("/") }
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        std::boxed::Box::new(orbit_executor_incus::Local::at(self.0.to_str().expect("utf-8")))
    }
    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> { Err(format!("a process ran: {argv:?}")) }
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> { Err(format!("a process ran: {argv:?}")) }
    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> { Err(format!("a process ran: {argv:?}")) }
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> { Err(format!("a process ran: {argv:?}")) }
    fn blob(&self, _: &str) -> Result<Vec<u8>, String> { Err("no blobs".to_owned()) }
}

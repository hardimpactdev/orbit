//! [`Local`] against a fake Incus on a scratch unix socket: it answers the exec request, the operation read, the four
//! websockets and the wait, and records every request line. Like Incus, it writes an exec's output to a log file under its
//! log folder only when the request asks for `record-output`.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

use crate::api::{API_FAILED, TIMEOUT};
use crate::local::{Local, LocalCommand};

const OP: &str = "4f1e2b7c-1d6a-4c55-9a3e-0b2f6d8e9a10";

#[derive(Clone, Copy)]
enum Script {
    /// Echo standard input to standard output, write `warn` to standard error, exit 3.
    Echo,
    /// Run until a signal comes on the control websocket: the client's deadline must kill it.
    Hang,
    /// Writes a line in two frames, then waits for cancellation.
    Follow,
    /// Write more output than any test allows.
    Flood,
    /// Never answer the handshake of the standard output websocket.
    Mute,
}

#[derive(Default)]
struct Seen {
    lines: Vec<String>,
    exec_body: Option<Value>,
    stdin: Vec<u8>,
    control: Vec<String>,
}

struct Fake {
    root: tempfile::TempDir,
    seen: Arc<Mutex<Seen>>,
}

impl Fake {
    fn new(script: Script) -> Self {
        let root = tempfile::tempdir().expect("a root");
        std::fs::create_dir_all(root.path().join("log")).expect("the log folder");
        let listener = UnixListener::bind(root.path().join("unix.socket")).expect("a socket");
        let seen = Arc::new(Mutex::new(Seen::default()));
        let state = Arc::clone(&seen);
        let logs = root.path().join("log");
        thread::spawn(move || {
            let stdout = Arc::new(Mutex::new(None::<WebSocket<UnixStream>>));
            let stderr = Arc::new(Mutex::new(None::<WebSocket<UnixStream>>));
            let finished = Arc::new(Mutex::new(None::<i64>));
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let (state, logs, stdout, stderr, finished) = (
                    Arc::clone(&state),
                    logs.clone(),
                    Arc::clone(&stdout),
                    Arc::clone(&stderr),
                    Arc::clone(&finished),
                );
                thread::spawn(move || {
                    serve(stream, script, &state, &logs, &stdout, &stderr, &finished);
                });
            }
        });
        Self { root, seen }
    }

    fn local(&self) -> Local {
        Local::at(
            self.root
                .path()
                .join("unix.socket")
                .to_str()
                .expect("utf-8"),
        )
    }

    /// The control messages, once the first one arrived: the kill reaches the fake on its own thread after the exec ended.
    fn control(&self) -> Vec<String> {
        let given_up = Instant::now() + Duration::from_secs(30);
        loop {
            let control = self.seen.lock().expect("seen").control.clone();
            if !control.is_empty() || Instant::now() > given_up {
                return control;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn logs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.root.path().join("log"))
            .expect("the log folder")
            .map(|entry| entry.expect("an entry").path())
            .collect()
    }
}

type Slot = Arc<Mutex<Option<WebSocket<UnixStream>>>>;

#[expect(
    clippy::too_many_lines,
    reason = "one fake server routes every endpoint the exec uses"
)]
fn serve(
    stream: UnixStream,
    script: Script,
    seen: &Mutex<Seen>,
    logs: &std::path::Path,
    stdout: &Slot,
    stderr: &Slot,
    finished: &Mutex<Option<i64>>,
) {
    let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut length = 0;
    let mut key = None;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("a header");
        if header == "\r\n" || header.is_empty() {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse().expect("a length");
        }
        if lower.starts_with("sec-websocket-key:") {
            key = Some(header.split_once(':').expect("a value").1.trim().to_owned());
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("a body");
    let mut parts = line.split_whitespace();
    let (method, path) = (
        parts.next().unwrap_or("").to_owned(),
        parts.next().unwrap_or("").to_owned(),
    );
    seen.lock().expect("seen").lines.push(format!(
        "{method} {}",
        path.split("?secret=").next().unwrap_or("")
    ));
    let mut stream = stream;
    let reply = |stream: &mut UnixStream, status: u16, value: &Value| {
        let text = value.to_string();
        let _ = write!(
            stream,
            "HTTP/1.0 {status} X\r\nContent-Length: {}\r\n\r\n{text}",
            text.len()
        );
    };
    let operation = format!("/1.0/operations/{OP}");
    let fds = json!({"0": "aa00", "1": "bb11", "2": "cc22", "control": "dd33"});
    if method == "POST" {
        let body: Value = serde_json::from_slice(&body).expect("a JSON body");
        if body["record-output"] == true {
            std::fs::write(logs.join(format!("exec_{OP}.stdout")), b"recorded").expect("a log");
        }
        seen.lock().expect("seen").exec_body = Some(body);
        reply(
            &mut stream,
            202,
            &json!({"type": "async", "operation": operation, "metadata": {"metadata": {"fds": fds}}}),
        );
        return;
    }
    if method == "GET" && path == "/1.0/network-acls/missing?project=default" {
        reply(
            &mut stream,
            404,
            &json!({"type": "error", "error_code": 404, "error": "Network ACL not found"}),
        );
        return;
    }
    if method == "GET" && path == "/1.0/network-acls/broken?project=default" {
        reply(
            &mut stream,
            500,
            &json!({"type": "error", "error_code": 500, "error": "database locked"}),
        );
        return;
    }
    if method == "GET" && path == "/1.0/network-acls/present?project=default" {
        reply(
            &mut stream,
            200,
            &json!({"type": "sync", "metadata": {"egress": []}}),
        );
        return;
    }
    if method == "GET" && path == operation {
        // As Incus does: a read of the operation leaves its websocket secrets out; only the exec's own answer holds them.
        reply(
            &mut stream,
            200,
            &json!({"type": "sync", "metadata": {"id": OP, "metadata": {}}}),
        );
        return;
    }
    if method == "GET" && path.starts_with(&format!("{operation}/wait")) {
        for _ in 0..200 {
            if let Some(code) = *finished.lock().expect("finished") {
                reply(
                    &mut stream,
                    200,
                    &json!({"type": "sync", "metadata": {"status_code": 200, "metadata": {"return": code}}}),
                );
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        reply(
            &mut stream,
            200,
            &json!({"type": "sync", "metadata": {"status_code": 103}}),
        );
        return;
    }
    if matches!(script, Script::Mute) && path.ends_with("?secret=bb11") {
        thread::sleep(Duration::from_secs(60));
        return;
    }
    let Some(key) = key else {
        reply(
            &mut stream,
            404,
            &json!({"type": "error", "error_code": 404, "error": "not found"}),
        );
        return;
    };
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let _ = write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let socket = WebSocket::from_raw_socket(stream, Role::Server, None);
    let secret = path.split("?secret=").nth(1).unwrap_or("").to_owned();
    match secret.as_str() {
        "dd33" => {
            let mut socket = socket;
            while let Ok(message) = socket.read() {
                if let Message::Text(text) = message {
                    seen.lock().expect("seen").control.push(text.to_string());
                    *finished.lock().expect("finished") = Some(137);
                }
            }
        }
        "aa00" => {
            let mut socket = socket;
            let mut input = Vec::new();
            loop {
                match socket.read() {
                    Ok(Message::Binary(data)) => input.extend_from_slice(&data),
                    Ok(Message::Text(_) | Message::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
            seen.lock().expect("seen").stdin.clone_from(&input);
            // The command runs once its input ended.
            let (Some(mut out), Some(mut err)) = (wait_slot(stdout), wait_slot(stderr)) else {
                return;
            };
            match script {
                Script::Echo => {
                    let _ = out.send(Message::binary(input));
                    let _ = err.send(Message::binary(b"warn".to_vec()));
                    let _ = out.close(None);
                    let _ = err.close(None);
                    let _ = out.flush();
                    let _ = err.flush();
                    *finished.lock().expect("finished") = Some(3);
                }
                Script::Hang | Script::Follow => {
                    if matches!(script, Script::Follow) {
                        let _ = out.send(Message::binary(b"new ".to_vec()));
                        let _ = out.send(Message::binary(b"entry\n".to_vec()));
                    }
                    let killed = Instant::now() + Duration::from_secs(60);
                    while finished.lock().expect("finished").is_none() && Instant::now() < killed {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Script::Mute => {}
                Script::Flood => {
                    let _ = out.send(Message::binary(vec![b'x'; 4096]));
                    thread::sleep(Duration::from_secs(3));
                }
            }
        }
        "bb11" => *stdout.lock().expect("slot") = Some(socket),
        "cc22" => *stderr.lock().expect("slot") = Some(socket),
        _ => {}
    }
}

fn wait_slot(slot: &Slot) -> Option<WebSocket<UnixStream>> {
    for _ in 0..200 {
        if let Some(socket) = slot.lock().expect("slot").take() {
            return Some(socket);
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

fn argv() -> Vec<String> {
    [
        "/usr/bin/env",
        "-i",
        "/opt/conn-server",
        "auth",
        "session",
        "list",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn command<'a>(argv: &'a [String], stdin: Option<&'a [u8]>, max_output: usize) -> LocalCommand<'a> {
    LocalCommand {
        argv,
        uid: 2750,
        gid: 2750,
        cwd: "/",
        stdin,
        max_output,
    }
}

#[test]
fn exec_streams_output_in_memory_and_records_nothing() {
    let fake = Fake::new(Script::Echo);
    let argv = argv();
    let executed = fake
        .local()
        .exec(
            "orbit-instances",
            "instance-7",
            &command(&argv, Some(b"Authorization: x\n"), 1024),
            Instant::now() + Duration::from_secs(5),
        )
        .expect("the exec");
    assert_eq!(executed.code, 3);
    assert_eq!(executed.stdout, b"Authorization: x\n");
    assert_eq!(executed.stderr, b"warn");
    let seen = fake.seen.lock().expect("seen");
    let body = seen.exec_body.as_ref().expect("the exec request");
    assert_eq!(body["record-output"], false);
    assert_eq!(body["wait-for-websocket"], true);
    assert_eq!(body["interactive"], false);
    assert_eq!(
        (
            body["user"].clone(),
            body["group"].clone(),
            body["cwd"].clone()
        ),
        (json!(2750), json!(2750), json!("/"))
    );
    assert_eq!(body["command"], json!(argv));
    assert_eq!(body["environment"], json!({}));
    assert_eq!(seen.stdin, b"Authorization: x\n");
    assert!(
        seen.control.is_empty(),
        "no signal for a command that ended"
    );
    assert!(
        seen.lines.iter().all(|line| !line.contains("/logs")),
        "no log read or delete: {:?}",
        seen.lines
    );
    assert_eq!(
        seen.lines[0],
        "POST /1.0/instances/instance-7/exec?project=orbit-instances"
    );
    drop(seen);
    assert!(
        fake.logs().is_empty(),
        "nothing in the host's log folder: {:?}",
        fake.logs()
    );
}

#[test]
fn live_exec_delivers_output_before_exit_and_kills_a_cancelled_reader() {
    let fake = Fake::new(Script::Follow);
    let cancel = crate::local::OutputCancel::default();
    fake.local()
        .exec_stdout(
            "p",
            "instance-7",
            &command(&argv(), None, 1024),
            Instant::now() + Duration::from_secs(5),
            Some(&cancel),
            |reader| {
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert_eq!(line, "new entry\n");
                cancel.cancel();
                assert_eq!(reader.read_line(&mut line)?, 0);
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(fake.control(), [r#"{"command":"signal","signal":9}"#]);
    assert_eq!(fake.logs(), Vec::<PathBuf>::new());
}

#[test]
fn cancelling_exec_with_a_stdout_reader_kills_the_command() {
    let fake = Fake::new(Script::Follow);
    let cancel = Arc::new(crate::local::OutputCancel::default());
    let signal = Arc::clone(&cancel);
    fake.local()
        .exec_read_stdout_cancellable(
            "p",
            "instance-7",
            &command(&argv(), None, 1024),
            Instant::now() + Duration::from_secs(5),
            &cancel,
            move |reader| {
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line)?;
                assert_eq!(line, b"new entry\n");
                signal.cancel();
                reader.read_to_end(&mut line)?;
                Ok(line)
            },
        )
        .expect_err("exec was cancelled");
    assert_eq!(fake.control(), [r#"{"command":"signal","signal":9}"#]);
}

#[test]
fn a_command_past_the_deadline_is_killed() {
    let fake = Fake::new(Script::Hang);
    let argv = argv();
    let failure = fake
        .local()
        .exec(
            "p",
            "instance-7",
            &command(&argv, None, 1024),
            Instant::now() + Duration::from_secs(2),
        )
        .expect_err("a timeout");
    assert_eq!(failure.code, TIMEOUT, "{}", failure.detail);
    assert_eq!(fake.control(), [r#"{"command":"signal","signal":9}"#]);
    assert_eq!(fake.logs(), Vec::<PathBuf>::new());
}

#[test]
fn a_websocket_handshake_past_the_deadline_is_a_timeout_and_kills() {
    let fake = Fake::new(Script::Mute);
    let argv = argv();
    let failure = fake
        .local()
        .exec(
            "p",
            "instance-7",
            &command(&argv, None, 1024),
            Instant::now() + Duration::from_secs(1),
        )
        .expect_err("a timeout");
    assert_eq!(failure.code, TIMEOUT, "{}", failure.detail);
    assert_eq!(fake.control(), [r#"{"command":"signal","signal":9}"#]);
}

#[test]
fn output_over_the_bound_fails_and_kills() {
    let fake = Fake::new(Script::Flood);
    let argv = argv();
    let failure = fake
        .local()
        .exec(
            "p",
            "instance-7",
            &command(&argv, None, 1024),
            Instant::now() + Duration::from_secs(2),
        )
        .expect_err("over the bound");
    assert_eq!(failure.code, API_FAILED);
    assert_eq!(fake.control().len(), 1);
}

#[test]
fn a_stdout_reader_can_stop_an_exec_at_its_bound() {
    let fake = Fake::new(Script::Flood);
    let argv = argv();
    let output = fake
        .local()
        .exec_read_stdout(
            "p",
            "instance-7",
            &command(&argv, None, 1024),
            Instant::now() + Duration::from_secs(5),
            |stream| {
                let mut bytes = vec![0; 1024];
                stream.read_exact(&mut bytes)?;
                Ok(bytes)
            },
        )
        .expect("a bounded stdout read");
    assert_eq!(output.stdout, vec![b'x'; 1024]);
    assert_eq!(fake.control(), [r#"{"command":"signal","signal":9}"#]);
    assert_eq!(fake.logs(), Vec::<PathBuf>::new());
}

#[test]
fn query_reads_only_paths_under_the_api() {
    let fake = Fake::new(Script::Echo);
    let local = fake.local();
    assert_eq!(
        local
            .query::<Value>("/etc/passwd", Instant::now() + Duration::from_secs(1))
            .expect_err("refused")
            .code,
        "incus.input_invalid"
    );
    assert_eq!(
        local
            .query::<Value>("/1.0 x", Instant::now() + Duration::from_secs(1))
            .expect_err("refused")
            .code,
        "incus.input_invalid"
    );
    assert!(local
        .exec(
            "p",
            "../x",
            &command(&argv(), None, 1),
            Instant::now() + Duration::from_secs(1)
        )
        .is_err());
    assert_eq!(fake.seen.lock().expect("seen").lines, Vec::<String>::new());
}

#[test]
fn query_optional_treats_only_404_as_missing() {
    let fake = Fake::new(Script::Echo);
    let local = fake.local();
    let deadline = Instant::now() + Duration::from_secs(2);
    assert_eq!(
        local
            .query_optional::<Value>("/1.0/network-acls/present?project=default", deadline)
            .expect("200"),
        Some(json!({"egress": []}))
    );
    assert_eq!(
        local
            .query_optional::<Value>("/1.0/network-acls/missing?project=default", deadline)
            .expect("404 is None"),
        None
    );
    let err = local
        .query_optional::<Value>("/1.0/network-acls/broken?project=default", deadline)
        .expect_err("500 must fail");
    assert_eq!(err.code, API_FAILED);
}

#[test]
fn a_large_file_streams_once_in_each_direction() {
    use crate::{FileOwner, FilePath};

    let temp = tempfile::tempdir().expect("a socket directory");
    let socket = temp.path().join("files.sock");
    let listener = UnixListener::bind(&socket).expect("an Incus socket");
    let bytes = (0_u8..=255)
        .cycle()
        .take(128 * 1024 + 19)
        .collect::<Vec<_>>();
    let len = bytes.len();
    let serve = thread::spawn(move || {
        let mut uploaded = Vec::new();
        for method in ["POST", "GET"] {
            let (mut client, _) = listener.accept().expect("one request");
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("a read timeout");
            let mut reader = BufReader::new(&mut client);
            let mut line = String::new();
            reader.read_line(&mut line).expect("the request line");
            assert_eq!(
                line,
                format!(
                    "{method} /1.0/instances/demo/files?project=orbit-dev&path=%2Fsrv%2Fa%20b HTTP/1.0\r\n"
                )
            );
            let mut headers = Vec::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).expect("a header"), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push(line.clone());
            }
            if method == "POST" {
                assert!(
                    headers.contains(&format!("Content-Length: {len}\r\n")),
                    "upload length"
                );
                for header in [
                    "X-Incus-type: file",
                    "X-Incus-uid: 1000",
                    "X-Incus-gid: 1001",
                    "X-Incus-mode: 0640",
                ] {
                    assert!(
                        headers.contains(&format!("{header}\r\n")),
                        "missing {header}"
                    );
                }
                reader
                    .take(u64::try_from(len).expect("file length"))
                    .read_to_end(&mut uploaded)
                    .expect("file upload");
                client
                    .write_all(b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .expect("upload response");
            } else {
                write!(client, "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 1000\r\nX-Incus-gid: 1001\r\nX-Incus-mode: 0640\r\nContent-Length: {}\r\n\r\n", uploaded.len()).expect("download headers");
                client.write_all(&uploaded).expect("file download");
            }
        }
        uploaded
    });
    let local = Local::at(socket.to_str().expect("UTF-8 socket"));
    let path = FilePath::new("orbit-dev", "demo", "/srv/a b").expect("a guest file");
    let deadline = Instant::now() + Duration::from_secs(5);
    let owner = FileOwner {
        uid: 1000,
        gid: 1001,
        mode: 0o640,
    };
    local
        .put_file(
            path,
            owner,
            u64::try_from(len).expect("file length"),
            bytes.as_slice(),
            deadline,
        )
        .expect("one upload");
    let mut downloaded = Vec::new();
    let read = local
        .get_file(path, &mut downloaded, deadline)
        .expect("one download");
    assert_eq!(read, Some(owner), "the file owner");
    assert_eq!(
        serve.join().expect("the fake Incus"),
        bytes,
        "uploaded bytes"
    );
    assert_eq!(downloaded, bytes, "downloaded bytes");
}

#[test]
fn symlink_requests_send_a_target_and_read_the_target_reported_by_incus() {
    use crate::{fake::Fake, FileKind, FilePath};

    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    let path = FilePath::new("orbit-dev", "demo", "/etc/mask").expect("a validated path");
    let deadline = Instant::now() + Duration::from_secs(5);
    let response = concat!(
        "HTTP/1.0 200 OK\r\nX-Incus-type: symlink\r\n",
        "X-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0777\r\n",
        "Content-Length: 9\r\n\r\n/dev/null"
    );
    fake.file_exchange(
        "GET /1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fmask HTTP/1.0",
        &[],
        b"",
        b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n",
    );
    fake.file_exchange(
        "POST /1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fmask HTTP/1.0",
        &["X-Incus-type: symlink", "Content-Length: 9"],
        b"/dev/null",
        b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n",
    );
    fake.file_exchange(
        "HEAD /1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fmask HTTP/1.0",
        &[],
        b"",
        response
            .split_once("/dev/null")
            .expect("headers and body")
            .0
            .as_bytes(),
    );
    fake.file_exchange(
        "GET /1.0/instances/demo/files?project=orbit-dev&path=%2Fetc%2Fmask HTTP/1.0",
        &[],
        b"",
        response.as_bytes(),
    );
    assert_eq!(
        local.read_symlink(path, deadline).expect("missing link"),
        None
    );
    local
        .make_symlink(path, "/dev/null", deadline)
        .expect("create link");
    let info = local
        .stat_file(path, deadline)
        .expect("stat link")
        .expect("link exists");
    assert_eq!(info.kind, FileKind::Symlink);
    assert_eq!(
        local
            .read_symlink(path, deadline)
            .expect("read link")
            .as_deref(),
        Some("/dev/null")
    );
    fake.assert_file_exchanges_finished();
}

#[test]
fn a_link_read_refuses_a_regular_file_or_a_short_reply() {
    use crate::{fake::Fake, FilePath};

    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    let path = FilePath::new("default", "demo", "/mask").expect("a validated path");
    let deadline = Instant::now() + Duration::from_secs(5);
    for kind in ["file", "symlink"] {
        let response = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0777\r\nContent-Length: 9\r\n\r\n/dev"
        );
        fake.file_exchange(
            "GET /1.0/instances/demo/files?project=default&path=%2Fmask HTTP/1.0",
            &[],
            b"",
            response.as_bytes(),
        );
        assert!(local.read_symlink(path, deadline).is_err(), "{kind}");
    }
    fake.assert_file_exchanges_finished();
}

#[test]
fn recursive_deletion_asks_incus_to_remove_the_whole_tree() {
    use crate::{fake::Fake, FilePath};

    let fake = Fake::new();
    let local = Local::at(&fake.socket());
    let path = FilePath::new("default", "demo", "/var/state").expect("a validated path");
    let deadline = Instant::now() + Duration::from_secs(5);
    for status in ["200 OK", "404 Not Found"] {
        let reply = format!("HTTP/1.0 {status}\r\nContent-Length: 0\r\n\r\n");
        fake.file_exchange(
            "DELETE /1.0/instances/demo/files?project=default&path=%2Fvar%2Fstate HTTP/1.0",
            &["X-Incus-force: true"],
            b"",
            reply.as_bytes(),
        );
    }
    assert!(local.delete_tree(path, deadline).expect("remove tree"));
    assert!(!local
        .delete_tree(path, deadline)
        .expect("tree already absent"));
    fake.assert_file_exchanges_finished();
}

#[test]
fn parent_offers_take_only_names_and_restore_uses_the_named_snapshot() {
    let fake = crate::fake::Fake::new();
    let local = Local::at(&fake.socket());
    let until = Instant::now() + Duration::from_secs(10);
    for bad in [
        "",
        "..",
        "a/b",
        "a%2fb",
        "a?project=b",
        "a#b",
        "/1.0/instances/i",
    ] {
        for (project, pool, name) in [(bad, "pool", "src"), ("p", bad, "src"), ("p", "pool", bad)] {
            assert_eq!(
                local
                    .volume_offer(project, pool, name, until)
                    .expect_err("outside custom volume")
                    .code,
                "incus.input_invalid"
            );
        }
    }
    let path = "/1.0/storage-pools/pool/volumes/custom/src?project=p";
    assert!(local
        .migration_offer(path, &json!({"migration":true}), until)
        .is_err());
    assert_eq!(fake.calls(), Vec::new());
    fake.insert(path, json!({"name":"src"}));
    let (_, tag) = local
        .query_tagged::<Value>(path, until)
        .expect("read")
        .expect("present");
    local
        .volume_restore(
            "p",
            "pool",
            "src",
            "seed-1234567",
            &tag.expect("ETag"),
            until,
        )
        .expect("restore");
    let calls = fake.calls();
    assert_eq!(calls[1].method, "PUT");
    assert_eq!(calls[1].target, path);
    assert_eq!(calls[1].body, json!({"restore":"seed-1234567"}));
}

fn migration_request(listener: &UnixListener) -> (UnixStream, String, Value) {
    let (mut stream, _) = listener.accept().expect("request");
    let mut reader = BufReader::new(&mut stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let mut len = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).expect("header");
        if header.trim().is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("Content-Length: ") {
            len = value.trim().parse().expect("length");
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).expect("body");
    (
        stream,
        line,
        serde_json::from_slice::<Value>(&body).unwrap_or_default(),
    )
}

fn migration_reply(mut stream: UnixStream, body: &Value) {
    let text = body.to_string();
    write!(
        stream,
        "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{text}",
        text.len()
    )
    .expect("reply");
}

// The fake accepts both control and fs in either order. It withholds both
// operation receipts until it has received the complete, reframed streams.
fn local_migration(receiver_status: u16) {
    let root = tempfile::tempdir().expect("scratch");
    let path = root.path().join("socket");
    let local = Local::at(path.to_str().expect("a path"));
    let listener = UnixListener::bind(path).expect("bind");
    let daemon = thread::spawn(move || {
        for side in ["source", "target"] {
            let (stream, line, body) = migration_request(&listener);
            if side == "source" {
                assert!(
                    line.starts_with("POST /1.0/storage-pools/pool/volumes/custom/live?project=p ")
                );
                assert_eq!(
                    body,
                    json!({"name":"live","migration":true,"live":false,"volume_only":false})
                );
            } else {
                assert_eq!(body["source"]["refresh"], true);
            }
            migration_reply(
                stream,
                &json!({"type":"async","operation":format!("/1.0/operations/{side}"),
                "metadata":{"metadata":{"control":format!("{side}-ctl"),"fs":format!("{side}-fs")}}}),
            );
        }
        let mut sockets = std::collections::BTreeMap::new();
        for _ in 0..4 {
            let (stream, _) = listener.accept().expect("WebSocket");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("timeout");
            let mut key = String::new();
            let socket = tungstenite::accept_hdr(
                stream,
                |req: &tungstenite::handshake::server::Request, response| {
                    key = req.uri().query().expect("secret").to_owned();
                    Ok(response)
                },
            )
            .expect("upgrade");
            sockets.insert(key, socket);
        }
        let mut relay = |from: &str, to: &str, frame: &Message, expected: &Message| {
            sockets
                .get_mut(&format!("secret={from}"))
                .expect("sender")
                .send(frame.clone())
                .expect("send");
            let received = sockets
                .get_mut(&format!("secret={to}"))
                .expect("receiver")
                .read()
                .expect("frame");
            assert_eq!(&received, expected);
        };
        // The receiver learns of the kept snapshot from the two headers. Everything after them passes unchanged, also
        // when it looks like one.
        let header = |names: &[&str]| {
            let list: Vec<_> = names.iter().map(|n| json!({"name":n,"guid":"1"})).collect();
            Message::binary(json!({"snapshot_datasets":list}).to_string().into_bytes())
        };
        let (index, plain) = (Message::binary(b"{}".to_vec()), header(&["new"]));
        relay("source-fs", "target-fs", &index, &index);
        relay("source-fs", "target-fs", &plain, &header(&["old", "new"]));
        relay("source-fs", "target-fs", &plain, &plain);
        relay("target-fs", "source-fs", &plain, &plain);
        let offer = Message::binary(vec![8, 2]);
        let mut named = vec![8, 2, 0x22, 3];
        named.extend(b"old\x2a\x0d\x0a\x03old\x20\0\x30\0\x38\0\x40\x05");
        relay("source-ctl", "target-ctl", &offer, &Message::binary(named));
        relay("source-ctl", "target-ctl", &offer, &offer);
        for (from, to) in [("source-fs", "target-fs"), ("target-ctl", "source-ctl")] {
            for frame in [Message::binary(vec![0, 255, 42]), Message::text("")] {
                relay(from, to, &frame, &frame);
            }
        }
        drop(sockets);
        let mut waits = Vec::new();
        for _ in 0..2 {
            let (stream, line, _) = migration_request(&listener);
            assert!(line.contains("/wait?timeout="));
            waits.push((stream, line));
        }
        waits.sort_by(|a, b| a.1.cmp(&b.1));
        for (stream, line) in waits {
            let status = if line.contains("/target/") {
                receiver_status
            } else {
                200
            };
            migration_reply(
                stream,
                &json!({"type":"sync","metadata":{"status_code":status,"err":"GUID mismatch secret=private"}}),
            );
        }
        if receiver_status != 200 {
            let (stream, line, _) = migration_request(&listener);
            assert!(line.starts_with("DELETE /1.0/operations/source "));
            migration_reply(stream, &json!({"type":"sync","metadata":{}}));
        }
    });
    let body = json!({"name":"base","source":{"type":"migration","mode":"push","live":false,"volume_only":false,"refresh":true}});
    let result = local.migrate_volume(
        "p",
        "pool",
        "live",
        &body,
        &[crate::KeptSnapshot {
            name: "old".into(),
            guid: "1".into(),
            created_at: 5,
        }],
        Instant::now() + Duration::from_secs(20),
    );
    daemon.join().expect("fake migration");
    if receiver_status == 200 {
        result.expect("both operations completed");
    } else {
        let failure = result.expect_err("receiver failure");
        assert_eq!(failure.code, "incus.guid_mismatch");
        assert!(!failure.detail.contains("private"));
    }
}

#[test]
fn loopback_preserves_barriers_and_cancels_the_sibling_on_failure() {
    local_migration(200);
    local_migration(400);
}

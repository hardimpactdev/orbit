//! A fake Incus for this crate's tests: one unix socket, one JSON document per request target.
//!
//! `GET` answers the document. `POST` to a collection stores the body at `<collection>/<name><query>`, and a profile
//! create records `project` from the query, as Incus does. `PUT` and `PATCH` replace the keys they carry, under the
//! `ETag` of the last read, and `PATCH` merges a `config` object (an empty value removes that key). A network `PATCH`
//! that omits `description` clears it, as Incus does when `networkPatch` delegates to `networkPut`. `DELETE` removes
//! the document. A write whose `If-Match` is not the current `ETag` answers 412 and changes nothing. As in Incus, a
//! project's `PUT` is stored some time after that check, over whatever another write stored in between.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

use crate::read::encode;

/// How long after its `ETag` check a project's `PUT` is stored.
const PROJECT_WRITE_GAP: std::time::Duration = std::time::Duration::from_millis(10);

/// One request the fake answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The HTTP method.
    pub method: String,
    /// The path and query, as the client sent them.
    pub target: String,
    /// The `If-Match` header, when the client sent one.
    pub if_match: Option<String>,
    /// The JSON body, or null when the request had none.
    pub body: Value,
    /// The metadata answered for this request.
    pub response: Value,
}

#[derive(Debug)]
struct Doc {
    body: Value,
    version: u32,
    /// When false, a `GET` answers no `ETag`, as a malformed Incus.
    etag: bool,
    /// When set, the next `GET` answers this once, then the stored body.
    next_get: Option<Value>,
}

#[derive(Debug)]
struct FileExchange {
    request: String,
    headers: Vec<String>,
    body: Vec<u8>,
    reply: Vec<u8>,
}

#[derive(Debug)]
struct State {
    docs: BTreeMap<String, Doc>,
    calls: Vec<Call>,
    files: Option<VecDeque<FileExchange>>,
    /// A body the `GET` after the next successful write of that target answers once.
    staged_read: BTreeMap<String, Value>,
    /// Counter for async operations emitted by the fake.
    next_op: u64,
    /// When set, the async operation for custom volume migration finishes with this error.
    volume_migration_error: Option<String>,
    /// When set, `POST` custom volume migration is refused immediately with `(status, error)`.
    volume_migration_refuse: Option<(u16, String)>,
    /// How a command run through the exec API ends, when the test gives one.
    exec: Option<ExecHandler>,
    /// The exec operations whose websockets are open or still to connect, by secret.
    sockets: BTreeMap<String, (String, Channel)>,
    /// The exec operations by id: their reply and the output websockets once connected.
    runs: BTreeMap<String, Run>,
    /// Guest files when no file exchange is queued, by file URL.
    guest_files: BTreeMap<String, GuestFile>,
    /// When set, a publish makes its image and alias, then its operation fails, as a lost answer looks.
    publish_fails: bool,
    /// Stdin payloads captured on exec stdin websockets, keyed by `(instance, argv, stdin_bytes)`.
    exec_stdins: Vec<(String, Vec<String>, Vec<u8>)>,
    /// When set, the next `PUT .../state` with `action == "start"` fails once with this error.
    fail_next_start: Option<String>,
    /// When set, the next `POST .../exec` whose `argv[0]` matches returns `status_code: 103` on `/wait`.
    timeout_next_exec_argv0: Option<String>,
    /// When set, the next exec with this `argv[0]` never gets its standard output websocket's handshake answered.
    mute_next_exec_argv0: Option<String>,
    /// The execs whose standard output websocket stays unanswered, by id.
    muted: Vec<String>,
    /// When true, `DELETE /1.0/instances/...` fails with HTTP 500 instead of deleting the document.
    fail_instance_deletes: bool,
    /// How the next request of this method and path fails, once.
    fail_next: Option<(String, String, Fault)>,
    /// Config another writer stores just before the next write of that target.
    overtakes: BTreeMap<String, Value>,
}

/// How [`Fake::fail_next`] fails a request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Fault {
    /// Incus refuses the request with this HTTP status.
    Refused(u16),
    /// Incus starts an operation and no longer holds it when the caller waits, so its outcome is unknown.
    LostWait,
    /// Incus starts an operation and ends it as failed with this error.
    Failed(String),
}

/// How [`Fake::on_exec`] answers one command: its exit code and outputs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecReply {
    /// The exit code.
    pub code: i64,
    /// What the command writes to standard output.
    pub stdout: Vec<u8>,
    /// What the command writes to standard error.
    pub stderr: Vec<u8>,
}

#[derive(Clone)]
struct ExecHandler(Arc<ExecFn>);

type ExecFn = dyn Fn(&str, &[String]) -> ExecReply + Send + Sync;

impl std::fmt::Debug for ExecHandler {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("ExecHandler")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Channel {
    Control,
    Stdin,
    Stdout,
    Stderr,
}

#[derive(Debug)]
struct Run {
    instance: String,
    argv: Vec<String>,
    reply: ExecReply,
    stdout: Option<WebSocket<UnixStream>>,
    stderr: Option<WebSocket<UnixStream>>,
}

#[derive(Debug, Clone)]
struct GuestFile {
    kind: String,
    uid: u32,
    gid: u32,
    mode: u32,
    content: Vec<u8>,
}

/// The socket and the documents behind it.
/// Dropping the fake wakes and joins the listener before removing the scratch directory.
#[derive(Debug)]
pub struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    state: Arc<Mutex<State>>,
    shutdown: Arc<AtomicBool>,
    listener_thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let woke = std::os::unix::net::UnixStream::connect(&self.socket).is_ok();
        if let Some(handle) = self.listener_thread.take() {
            // If a test removed the socket path, the listener may still be blocked in accept.
            if woke || handle.is_finished() {
                let _ = handle.join();
            }
        }
    }
}

impl Default for Fake {
    fn default() -> Self {
        Self::new()
    }
}

impl Fake {
    /// An empty Incus on a socket in a scratch folder.
    ///
    /// # Panics
    ///
    /// Panics if the scratch directory or unix socket cannot be created.
    #[must_use]
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("unix.socket");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let state = Arc::new(Mutex::new(State {
            docs: BTreeMap::new(),
            calls: Vec::new(),
            files: None,
            staged_read: BTreeMap::new(),
            next_op: 0,
            volume_migration_error: None,
            volume_migration_refuse: None,
            exec: None,
            sockets: BTreeMap::new(),
            runs: BTreeMap::new(),
            guest_files: BTreeMap::new(),
            publish_fails: false,
            exec_stdins: Vec::new(),
            fail_next_start: None,
            timeout_next_exec_argv0: None,
            mute_next_exec_argv0: None,
            muted: Vec::new(),
            fail_instance_deletes: false,
            fail_next: None,
            overtakes: BTreeMap::new(),
        }));
        let shared = Arc::clone(&state);
        let shutdown = Arc::new(AtomicBool::new(false));
        let listener_shutdown = Arc::clone(&shutdown);
        let listener_thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                if listener_shutdown.load(Ordering::Acquire) {
                    break;
                }
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        Self {
            _dir: dir,
            socket: socket.display().to_string(),
            state,
            shutdown,
            listener_thread: Some(listener_thread),
        }
    }

    /// The socket path an order names.
    #[must_use]
    pub fn socket(&self) -> String {
        self.socket.clone()
    }

    /// Stores `body` at `target`, as a document Incus already holds. Its `ETag` is `"t1"`.
    ///
    /// A network that omits `project` takes the project in the query, as Incus fills that field from the project that
    /// holds the network. A body that already names one, such as `default` for a shared bridge, keeps it.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn insert(&self, target: &str, mut body: Value) {
        stamp_network_project(target, &mut body);
        let target = canonical_target(target);
        self.state.lock().expect("state").docs.insert(
            target,
            Doc {
                body,
                version: 1,
                etag: true,
                next_get: None,
            },
        );
    }

    /// After the next successful `PUT` or `PATCH` of `target`, one `GET` answers `body` and stores nothing of it.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn answer_after_write(&self, target: &str, body: Value) {
        self.state
            .lock()
            .expect("state")
            .staged_read
            .insert(canonical_target(target), body);
    }

    /// The next `GET` of `target` answers no `ETag`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn hide_etag(&self, target: &str) {
        let target = canonical_target(target);
        if let Some(doc) = self.state.lock().expect("state").docs.get_mut(&target) {
            doc.etag = false;
        }
    }

    /// The document at `target`, after the primitive ran.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn doc(&self, target: &str) -> Option<Value> {
        let target = canonical_target(target);
        self.state
            .lock()
            .expect("state")
            .docs
            .get(&target)
            .map(|doc| doc.body.clone())
    }

    /// Expects a file request and queues its raw HTTP reply.
    ///
    /// `request` is the HTTP request line. Each entry in `headers` must appear in the request.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn file_exchange(&self, request: &str, headers: &[&str], body: &[u8], reply: &[u8]) {
        self.state
            .lock()
            .expect("state")
            .files
            .get_or_insert_with(VecDeque::new)
            .push_back(FileExchange {
                request: request.into(),
                headers: headers.iter().map(|header| (*header).into()).collect(),
                body: body.into(),
                reply: reply.into(),
            });
    }

    /// Asserts that every expected file request arrived.
    ///
    /// # Panics
    ///
    /// Panics if an expected file request is still queued.
    pub fn assert_file_exchanges_finished(&self) {
        let state = self.state.lock().expect("state");
        assert!(
            state.files.as_ref().is_none_or(VecDeque::is_empty),
            "pending file requests: {:?}",
            state.files
        );
    }

    /// Every JSON request, in order.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.state.lock().expect("state").calls.clone()
    }

    /// Configures the outcome of subsequent custom-volume push migration async operations.
    ///
    /// Pass `Some(message)` to make `/1.0/operations/<id>/wait` finish with a failure carrying
    /// `message`, or `None` to succeed.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn set_volume_migration_error(&self, error: Option<&str>) {
        self.state.lock().expect("state").volume_migration_error = error.map(str::to_owned);
    }

    /// Configures an immediate HTTP error response for subsequent custom-volume push migration
    /// `POST` requests (before any async operation is created).
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn set_volume_migration_refuse(&self, error: Option<(u16, &str)>) {
        self.state.lock().expect("state").volume_migration_refuse =
            error.map(|(code, msg)| (code, msg.to_owned()));
    }

    /// Answers every command run through the exec API of a running instance with `handler`, given the instance name and
    /// the argv. Each exec is recorded as a `POST` call with its request body.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn on_exec(&self, handler: impl Fn(&str, &[String]) -> ExecReply + Send + Sync + 'static) {
        self.state.lock().expect("state").exec = Some(ExecHandler(Arc::new(handler)));
    }

    /// Makes each later image publish create its image and alias, then fail its operation, as a lost answer looks.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn lose_publish_answers(&self) {
        self.state.lock().expect("state").publish_fails = true;
    }

    /// Fails the next `PUT /1.0/instances/<name>/state` start call once with `error`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn fail_next_start(&self, error: impl Into<String>) {
        self.state.lock().expect("state").fail_next_start = Some(error.into());
    }

    /// Makes the next exec whose `argv[0]` matches `argv0` answer `status_code: 103` (still
    /// running / timed out) on `/wait`, deterministically triggering `incus.operation_timeout`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn timeout_next_exec(&self, argv0: impl Into<String>) {
        self.state.lock().expect("state").timeout_next_exec_argv0 = Some(argv0.into());
    }

    /// Makes the next exec whose `argv[0]` is `argv0` stall while it connects: its standard output websocket gets no
    /// handshake, so the command never starts.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn mute_next_exec(&self, argv0: impl Into<String>) {
        self.state.lock().expect("state").mute_next_exec_argv0 = Some(argv0.into());
    }

    /// Makes subsequent `DELETE /1.0/instances/...` calls fail with HTTP 500 instead of removing
    /// the instance document.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn fail_instance_deletes(&self) {
        self.state.lock().expect("state").fail_instance_deletes = true;
    }

    /// Fails the next `method` request of `path` (without its query) as `fault` says, and changes nothing.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn fail_next(&self, method: &str, path: &str, fault: Fault) {
        self.state.lock().expect("state").fail_next = Some((method.into(), path.into(), fault));
    }

    /// Lets another writer store the keys of `config` just before the next `PUT` or `PATCH` of `target`, which then
    /// carries an old `ETag`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn overtake_next_write(&self, target: &str, config: Value) {
        self.state
            .lock()
            .expect("state")
            .overtakes
            .insert(canonical_target(target), config);
    }

    /// Stores a guest file at the file `url` (`/1.0/instances/<name>/files?project=<p>&path=<path>`), as Incus would hold
    /// it, for the file requests answered when no exchange is queued.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    pub fn put_guest_file(&self, url: &str, owner: (u32, u32, u32), content: &[u8]) {
        self.state.lock().expect("state").guest_files.insert(
            url.to_owned(),
            GuestFile {
                kind: "file".into(),
                uid: owner.0,
                gid: owner.1,
                mode: owner.2,
                content: content.to_vec(),
            },
        );
    }

    /// The guest file at the file `url`: its owner, group, mode and content.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn guest_file(&self, url: &str) -> Option<((u32, u32, u32), Vec<u8>)> {
        self.state
            .lock()
            .expect("state")
            .guest_files
            .get(url)
            .map(|file| ((file.uid, file.gid, file.mode), file.content.clone()))
    }

    /// The file URL of every guest file, folder and link the fake holds, in order.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn guest_file_urls(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .guest_files
            .keys()
            .cloned()
            .collect()
    }

    /// Every recorded exec stdin payload as `(instance, argv, stdin_bytes)`.
    ///
    /// # Panics
    ///
    /// Panics if the internal mutex is poisoned.
    #[must_use]
    pub fn exec_stdins(&self) -> Vec<(String, Vec<String>, Vec<u8>)> {
        self.state.lock().expect("state").exec_stdins.clone()
    }
}

fn serve(mut stream: UnixStream, state_ref: &Mutex<State>) {
    let state = state_ref;
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let (head, body) = loop {
        let read = stream.read(&mut buffer).expect("a request");
        if read == 0 {
            return;
        }
        raw.extend_from_slice(&buffer[..read]);
        if let Some(split) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8(raw[..split].to_vec()).expect("UTF-8 headers");
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("Content-Length: "))
                .map_or(0, |n| n.parse().expect("a length"));
            while raw.len() < split + 4 + length {
                let read = stream.read(&mut buffer).expect("a body");
                raw.extend_from_slice(&buffer[..read]);
            }
            break (head, raw[split + 4..split + 4 + length].to_vec());
        }
    };
    let line = head.lines().next().expect("a request line");
    let mut parts = line.split(' ');
    let (method, target) = (
        parts.next().expect("a method").to_owned(),
        parts.next().expect("a target").to_owned(),
    );
    let mut state = state.lock().expect("state");
    let queued = state.files.is_some();
    if !queued && target.contains("/websocket?secret=") {
        drop(state);
        let key = head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("sec-websocket-key")
                .then(|| value.trim().to_owned())
        });
        websocket(stream, &target, key, state_ref);
        return;
    }
    if !queued && target.starts_with("/1.0/instances/") && target.contains("/files?") {
        let reply = guest_file(&mut state, &method, &target, &head, &body);
        state.calls.push(Call {
            method,
            target,
            if_match: None,
            body: Value::Null,
            response: Value::Null,
        });
        drop(state);
        let _ = stream.write_all(&reply);
        return;
    }
    let file_requests = state
        .files
        .as_mut()
        .filter(|_| target.starts_with("/1.0/instances/") && target.contains("/files?"));
    if let Some(file_requests) = file_requests {
        let exchange = file_requests.pop_front().expect("expected file request");
        drop(state);
        assert_eq!(line, exchange.request, "unexpected file request");
        assert!(
            exchange
                .headers
                .iter()
                .all(|header| head.lines().any(|line| line == header)),
            "{head}"
        );
        if method == "DELETE" {
            let force = head.lines().find(|line| line.starts_with("X-Incus-force:"));
            let expected = exchange
                .headers
                .iter()
                .find(|line| line.starts_with("X-Incus-force:"));
            assert_eq!(force, expected.map(String::as_str), "{head}");
        }
        assert_eq!(body, exchange.body, "wrong file request body for {line}");
        let _ = stream.write_all(&exchange.reply);
        return;
    }
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).expect("a JSON body")
    };
    let if_match = head
        .lines()
        .find_map(|line| line.strip_prefix("If-Match: "))
        .map(str::to_owned);
    let mut checked = if_match.clone();
    if method == "PUT" && target.starts_with("/1.0/projects/") {
        let key = canonical_target(&target);
        let current = |state: &State| state.docs.get(&key).map(|doc| tag(doc.version));
        if if_match.is_some() && if_match == current(&state) && !state.overtakes.contains_key(&key)
        {
            drop(state);
            std::thread::sleep(PROJECT_WRITE_GAP);
            state = state_ref.lock().expect("state");
            checked = current(&state);
        }
    }
    let reply = answer(&mut state, &method, &target, &body, checked.as_deref());
    state.calls.push(Call {
        method,
        target,
        if_match,
        body,
        response: reply.metadata.clone(),
    });
    drop(state);
    let envelope = if let Some(operation) = reply.async_operation {
        json!({
            "type": "async",
            "status": "Operation created",
            "status_code": 100,
            "operation": operation,
            "metadata": reply.metadata,
        })
    } else if (200..300).contains(&reply.status) {
        json!({"type": "sync", "status": "Success", "status_code": reply.status, "metadata": reply.metadata})
    } else {
        json!({"type": "error", "error_code": reply.status, "error": reply.metadata["error"].as_str().unwrap_or("failed")})
    };
    let text = envelope.to_string();
    let tag = reply
        .etag
        .map(|tag| format!("ETag: {tag}\r\n"))
        .unwrap_or_default();
    let reply = format!(
        "HTTP/1.0 {} X\r\nContent-Type: application/json\r\n{tag}Content-Length: {}\r\n\r\n{text}",
        reply.status,
        text.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

struct FakeReply {
    status: u16,
    metadata: Value,
    etag: Option<String>,
    async_operation: Option<String>,
}

impl FakeReply {
    fn sync(status: u16, metadata: Value, etag: Option<String>) -> Self {
        Self {
            status,
            metadata,
            etag,
            async_operation: None,
        }
    }

    fn async_op(operation: String, metadata: Value) -> Self {
        Self {
            status: 202,
            metadata,
            etag: None,
            async_operation: Some(operation),
        }
    }
}

/// The status, the metadata (or an error object), and the `ETag` when the document is still there.
fn answer(
    state: &mut State,
    method: &str,
    target: &str,
    body: &Value,
    if_match: Option<&str>,
) -> FakeReply {
    if let Some((_, _, fault)) = state
        .fail_next
        .take_if(|(on, path, _)| on == method && path == split_query(target).0)
    {
        return match fault {
            Fault::Refused(status) => {
                FakeReply::sync(status, json!({"error": "simulated refusal"}), None)
            }
            Fault::LostWait => FakeReply::async_op("/1.0/operations/lost".into(), Value::Null),
            Fault::Failed(error) => {
                let wait = json!({"status": "Failure", "status_code": 400, "err": error});
                let (_, operation) = next_operation(state, wait);
                FakeReply::async_op(operation, Value::Null)
            }
        };
    }
    match method {
        "GET" => {
            let key = resolve_get_key(&state.docs, target);
            if let Some(doc) = state.docs.get_mut(&key) {
                let etag = doc.etag.then(|| tag(doc.version));
                let body = doc.next_get.take().unwrap_or_else(|| doc.body.clone());
                return FakeReply::sync(200, body, etag);
            }
            if let Some(certs) = list_certificates(&state.docs, target) {
                return FakeReply::sync(200, certs, None);
            }
            if let Some(snapshots) = list_volume_snapshots(&state.docs, target) {
                return FakeReply::sync(200, snapshots, None);
            }
            if let Some(volumes) = list_custom_volumes(&state.docs, target) {
                return FakeReply::sync(200, volumes, None);
            }
            if let Some(images) = list_images(&state.docs, target) {
                return FakeReply::sync(200, images, None);
            }
            not_found()
        }
        "POST" if exec_target(target).is_some() => exec(state, target, body),
        "POST"
            if split_query(target).0 == "/1.0/images" && body["source"]["type"] == "instance" =>
        {
            publish(state, target, body)
        }
        "PUT" if state_target(target).is_some() => power(state, target, body),
        "DELETE" => {
            if state.fail_instance_deletes && split_query(target).0.starts_with("/1.0/instances/") {
                return FakeReply::sync(
                    500,
                    json!({"error": "simulated instance delete failure"}),
                    None,
                );
            }
            state
                .docs
                .remove(&canonical_target(target))
                .map_or_else(not_found, |_| FakeReply::sync(200, Value::Null, None))
        }
        "POST" => create(state, target, body),
        "PUT" | "PATCH" => write(state, method, target, body, if_match),
        _ => FakeReply::sync(400, json!({"error": "method"}), None),
    }
}

/// Incus 7.8's `checkMigrationServer`: a restricted project pushes only to a server that it lists as the authority of the
/// operation URL.
fn refused_migration(state: &State, query: &str, body: &Value) -> Option<FakeReply> {
    let operation = body["target"]["operation"].as_str()?;
    let project = query
        .split('&')
        .find_map(|part| part.strip_prefix("project="))?;
    let config = &state.docs.get(&format!("/1.0/projects/{project}"))?.body["config"];
    if config["restricted"] != "true" {
        return None;
    }
    let servers = config["restricted.migrations.servers"]
        .as_str()
        .unwrap_or_default();
    let host = operation.strip_prefix("https://")?.split('/').next()?;
    let error = if servers.is_empty() {
        "Restricted projects aren't allowed to use push mode migration".to_owned()
    } else if crate::project::split_servers(servers).any(|name| name.eq_ignore_ascii_case(host)) {
        return None;
    } else {
        format!("Migration server {host:?} isn't allowed in this project")
    };
    Some(FakeReply::sync(403, json!({ "error": error }), None))
}

fn create(state: &mut State, target: &str, body: &Value) -> FakeReply {
    let (collection, raw_query) = target
        .split_once('?')
        .map_or((target, ""), |(path, query)| (path, query));
    let query = if raw_query.is_empty() {
        String::new()
    } else {
        format!("?{raw_query}")
    };
    if custom_volume_document(collection)
        && body.get("migration").and_then(Value::as_bool) == Some(true)
    {
        if let Some((status, error)) = &state.volume_migration_refuse {
            return FakeReply::sync(*status, json!({"error": error}), None);
        }
        if !state.docs.contains_key(&canonical_target(target)) {
            return not_found();
        }
        if let Some(refusal) = refused_migration(state, raw_query, body) {
            return refusal;
        }
        state.next_op += 1;
        let id = format!("00000000-0000-0000-0000-{:012x}", state.next_op);
        let operation = format!("/1.0/operations/{id}");
        let wait_body = match &state.volume_migration_error {
            Some(err) => json!({"id": id, "status": "Failure", "status_code": 400, "err": err}),
            None => json!({"id": id, "status": "Success", "status_code": 200, "err": ""}),
        };
        state.docs.insert(
            format!("{operation}/wait"),
            Doc {
                body: wait_body,
                version: 1,
                etag: false,
                next_get: None,
            },
        );
        return FakeReply::async_op(
            operation,
            json!({"id": id, "class": "task", "status": "Running", "status_code": 103}),
        );
    }
    if collection == "/1.0/certificates" {
        let Some(cert_pem) = body.get("certificate").and_then(Value::as_str) else {
            return FakeReply::sync(400, json!({"error": "missing certificate"}), None);
        };
        let Ok(fingerprint) = crate::trust::certificate_fingerprint_pem(cert_pem) else {
            return FakeReply::sync(400, json!({"error": "invalid certificate"}), None);
        };
        let key = format!("/1.0/certificates/{fingerprint}");
        if state.docs.contains_key(&key) {
            return FakeReply::sync(
                409,
                json!({"error": "Certificate already in trust store"}),
                None,
            );
        }
        let stored = json!({
            "fingerprint": fingerprint,
            "name": body.get("name").and_then(Value::as_str).unwrap_or(""),
            "type": body.get("type").and_then(Value::as_str).unwrap_or("client"),
            "restricted": body.get("restricted").and_then(Value::as_bool).unwrap_or(false),
            "projects": body.get("projects").cloned().unwrap_or_else(|| json!([])),
            "certificate": cert_pem,
            "description": body.get("description").and_then(Value::as_str).unwrap_or(""),
        });
        state.docs.insert(
            key,
            Doc {
                body: stored,
                version: 1,
                etag: true,
                next_get: None,
            },
        );
        return FakeReply::sync(200, Value::Null, None);
    }
    let Some(name) = body["name"].as_str() else {
        return FakeReply::sync(400, json!({"error": "no name"}), None);
    };
    let rename = snapshot_segment(collection)
        .map(|segment| (segment, encode(&encode(name))))
        .or_else(|| volume_snapshot_segment(collection).map(|segment| (segment, encode(name))));
    if let Some((segment, name_encoded)) = rename {
        let prefix = &collection[..collection.len() - segment.len()];
        let destination = format!("{prefix}{name_encoded}{query}");
        if state.docs.contains_key(&destination) {
            return FakeReply::sync(409, json!({"error": "snapshot exists"}), None);
        }
        let Some(mut found) = state.docs.remove(&canonical_target(target)) else {
            return not_found();
        };
        found.body["name"] = json!(name);
        state.docs.insert(destination, found);
        return FakeReply::sync(200, Value::Null, None);
    }
    if custom_volume_collection(collection) && body["source"]["type"].as_str() == Some("copy") {
        let Some(source_pool) = body["source"]["pool"].as_str().filter(|s| !s.is_empty()) else {
            return FakeReply::sync(400, json!({"error": "missing source pool"}), None);
        };
        let Some(source_name) = body["source"]["name"].as_str().filter(|s| !s.is_empty()) else {
            return FakeReply::sync(400, json!({"error": "missing source name"}), None);
        };
        // A copy from another project names it; its snapshot is stored under that project's query.
        let source_query = body["source"]["project"]
            .as_str()
            .map_or_else(|| query.clone(), |project| format!("?project={project}"));
        let query = source_query.as_str();
        let source_key = if let Some((vol, snap)) = source_name.split_once('/') {
            format!(
                "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}{query}",
                encode(source_pool),
                encode(vol),
                encode(snap),
            )
        } else {
            format!(
                "/1.0/storage-pools/{}/volumes/custom/{}{query}",
                encode(source_pool),
                encode(source_name),
            )
        };
        if !state.docs.contains_key(&source_key) {
            return not_found();
        }
    }
    // An instance snapshot is stored under the JSON name. The path key is that name encoded twice:
    // Incus unescapes the snapshot segment twice, and the encoded URL is not the snapshot's name.
    let encoded = if instance_snapshot_collection(collection) {
        encode(&encode(name))
    } else {
        encode(name)
    };
    let key = format!("{collection}/{encoded}{query}");
    if state.docs.contains_key(&key) {
        return FakeReply::sync(409, json!({"error": "already exists"}), None);
    }
    let mut stored = body.clone();
    if collection == "/1.0/instances" && body["source"]["type"] == "copy" {
        stored["status"] = json!("Stopped");
        stored["config"]["volatile.uuid"] = json!(format!(
            "00000000-0000-4000-8000-{:012x}",
            state.calls.len()
        ));
    }
    if collection == "/1.0/instances" && body["source"]["type"] == "image" {
        stored["status"] = json!("Stopped");
        if let Some(fingerprint) = body["source"]["fingerprint"].as_str() {
            stored["config"]["volatile.base_image"] = json!(fingerprint);
        }
    }
    {
        let object = stored.as_object_mut().expect("an object body");
        object.entry("description").or_insert_with(|| json!(""));
        object.entry("config").or_insert_with(|| json!({}));
        object.entry("used_by").or_insert_with(|| json!([]));
        // A network created through the API is managed. Incus sets that; the request does not carry it.
        if collection == "/1.0/networks" {
            object.entry("managed").or_insert(json!(true));
        }
        // An Incus-managed file-backed btrfs pool stores its loop image under /var/lib/incus/disks.
        if collection == "/1.0/storage-pools"
            && object.get("driver").and_then(Value::as_str) == Some("btrfs")
        {
            if let Some(config) = object.get_mut("config").and_then(Value::as_object_mut) {
                if config.get("size").is_some() && !config.contains_key("source") {
                    config.insert(
                        "source".to_owned(),
                        json!(format!("/var/lib/incus/disks/{name}.img")),
                    );
                }
            }
        }
        if collection.ends_with("/profiles") {
            if let Some(project) = raw_query
                .split('&')
                .find_map(|part| part.strip_prefix("project="))
            {
                object.entry("project").or_insert_with(|| json!(project));
            }
        }
    }
    // Incus also sets `project` to the project that holds the network. The query names that project.
    stamp_network_project(&key, &mut stored);
    state.docs.insert(
        key,
        Doc {
            body: stored.clone(),
            version: 1,
            etag: true,
            next_get: None,
        },
    );
    FakeReply::sync(200, stored, None)
}

fn write(
    state: &mut State,
    method: &str,
    target: &str,
    body: &Value,
    if_match: Option<&str>,
) -> FakeReply {
    let target = canonical_target(target);
    let Some(doc) = state.docs.get_mut(&target) else {
        return not_found();
    };
    if let Some(Value::Object(config)) = state.overtakes.remove(&target) {
        doc.version += 1;
        for (key, value) in config {
            doc.body["config"][key] = value;
        }
    }
    if if_match != Some(tag(doc.version).as_str()) {
        return FakeReply::sync(412, json!({"error": "etag"}), None);
    }
    if method == "PUT"
        && target.starts_with("/1.0/certificates/")
        && body
            .get("type")
            .and_then(Value::as_str)
            .zip(doc.body.get("type").and_then(Value::as_str))
            .is_some_and(|(next, prev)| next != prev)
    {
        return FakeReply::sync(
            400,
            json!({"error": "The certificate type cannot be changed"}),
            None,
        );
    }
    let version = doc.version + 1;
    let mut stored = doc.body.clone();
    let object = stored.as_object_mut().expect("a stored object");
    if method == "PATCH" {
        if let Some(config) = body.get("config").and_then(Value::as_object) {
            let slot = object.entry("config").or_insert_with(|| json!({}));
            let slot = slot.as_object_mut().expect("config");
            for (key, value) in config {
                if value.as_str() == Some("") {
                    slot.remove(key);
                } else {
                    slot.insert(key.clone(), value.clone());
                }
            }
        }
    }
    for (key, value) in body.as_object().expect("an object body") {
        if method == "PATCH" && key == "config" {
            continue;
        }
        object.insert(key.clone(), value.clone());
    }
    // `networkPut` merges config the request omits, then stores the request's description, which is empty when omitted.
    if method == "PATCH" && body.get("description").is_none() && network_document(&target) {
        object.insert("description".to_owned(), json!(""));
    }
    let next_get = state.staged_read.remove(&target);
    let resized_pool_bytes = if method == "PATCH" && storage_pool_document(&target) {
        body.get("config")
            .and_then(|c| c.get("size"))
            .and_then(Value::as_str)
            .and_then(crate::pool::parse_pool_size)
    } else {
        None
    };
    state.docs.insert(
        target.clone(),
        Doc {
            body: stored.clone(),
            version,
            etag: true,
            next_get,
        },
    );
    if let Some(new_total) = resized_pool_bytes {
        let resources_key = format!("{target}/resources");
        if let Some(resources) = state.docs.get_mut(&resources_key) {
            if let Some(space) = resources
                .body
                .get_mut("space")
                .and_then(Value::as_object_mut)
            {
                space.insert("total".to_owned(), json!(new_total));
            }
        }
    }
    FakeReply::sync(200, stored, Some(tag(version)))
}

/// One storage pool document, not the collection and not a sub-resource such as `/resources`.
fn storage_pool_document(target: &str) -> bool {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    matches!(
        path.strip_prefix("/1.0/storage-pools/"),
        Some(name) if !name.is_empty() && !name.contains('/')
    )
}

/// Incus records the holding project on a network. A document that omits `project` takes it from the query.
fn stamp_network_project(target: &str, body: &mut Value) {
    let Some(project) = network_project(target) else {
        return;
    };
    let Some(object) = body.as_object_mut() else {
        return;
    };
    object
        .entry("project")
        .or_insert_with(|| Value::String(project.to_owned()));
}

/// The `project` query of one network document, when it names a project.
fn network_project(target: &str) -> Option<&str> {
    if !network_document(target) {
        return None;
    }
    let query = target.split_once('?').map_or("", |(_, query)| query);
    query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == "project" && !value.is_empty()).then_some(value)
    })
}

/// One network document, not the collection and not a sub-resource such as leases.
fn network_document(target: &str) -> bool {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    matches!(
        path.strip_prefix("/1.0/networks/"),
        Some(name) if !name.is_empty() && !name.contains('/')
    )
}

fn tag(version: u32) -> String {
    format!("\"t{version}\"")
}

/// The document key for `target`. An instance snapshot path is the name Incus keeps, encoded twice: the handler
/// unescapes the segment twice, so a stored key is never the encoded URL treated as the name.
fn canonical_target(target: &str) -> String {
    let (path, query) = split_query(target);
    let Some(segment) = snapshot_segment(path) else {
        return target.to_owned();
    };
    let Some(name) = unescape_snapshot(segment) else {
        return target.to_owned();
    };
    let mut key = path[..path.len() - segment.len()].to_owned();
    key.push_str(&encode(&encode(&name)));
    if let Some(query) = query {
        key.push('?');
        key.push_str(query);
    }
    key
}

/// A `GET` of an operation wait names the seconds left in the query. The operation itself is the path without it.
fn resolve_get_key(docs: &BTreeMap<String, Doc>, target: &str) -> String {
    let canonical = canonical_target(target);
    if docs.contains_key(&canonical) {
        return canonical;
    }
    let path = split_query(&canonical).0;
    if path.starts_with("/1.0/operations/") && path.ends_with("/wait") && docs.contains_key(path) {
        return path.to_owned();
    }
    canonical
}

fn split_query(target: &str) -> (&str, Option<&str>) {
    target
        .split_once('?')
        .map_or((target, None), |(path, query)| (path, Some(query)))
}

/// `/1.0/instances/<instance>/snapshots/<segment>`, the segment of one snapshot and not the collection.
fn snapshot_segment(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/1.0/instances/")?;
    let (instance, after) = rest.split_once('/')?;
    let segment = after.strip_prefix("snapshots/")?;
    (!instance.is_empty()
        && !instance.contains('/')
        && !segment.is_empty()
        && !segment.contains('/'))
    .then_some(segment)
}

fn volume_snapshot_segment(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/1.0/storage-pools/")?;
    let (_, after_pool) = rest.split_once("/volumes/custom/")?;
    let (_, segment) = after_pool.split_once("/snapshots/")?;
    (!segment.is_empty() && !segment.contains('/')).then_some(segment)
}

/// `/1.0/storage-pools/<pool>/volumes/custom`, the collection a custom volume create or copy posts to.
fn custom_volume_collection(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/1.0/storage-pools/") else {
        return false;
    };
    let Some((pool, tail)) = rest.split_once('/') else {
        return false;
    };
    !pool.is_empty() && tail == "volumes/custom"
}

/// `/1.0/storage-pools/<pool>/volumes/custom/<volume>`, one custom volume document.
fn custom_volume_document(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/1.0/storage-pools/") else {
        return false;
    };
    let Some((pool, after_pool)) = rest.split_once("/volumes/custom/") else {
        return false;
    };
    !pool.is_empty() && !after_pool.is_empty() && !after_pool.contains('/')
}

/// Lists stored certificate documents or URLs for `GET /1.0/certificates[?recursion=1]`.
fn list_certificates(docs: &BTreeMap<String, Doc>, target: &str) -> Option<Value> {
    let (path, query) = split_query(target);
    if path != "/1.0/certificates" {
        return None;
    }
    let recursion = query.is_some_and(|q| q.split('&').any(|part| part == "recursion=1"));
    let prefix = "/1.0/certificates/";
    let items: Vec<Value> = docs
        .iter()
        .filter_map(|(key, doc)| {
            let segment = key.strip_prefix(prefix)?;
            if segment.is_empty() || segment.contains(['/', '?']) {
                return None;
            }
            if recursion {
                Some(doc.body.clone())
            } else {
                Some(Value::String(key.clone()))
            }
        })
        .collect();
    Some(Value::Array(items))
}

/// Lists stored snapshot URLs for `GET /1.0/storage-pools/<pool>/volumes/custom/<vol>/snapshots`.
fn list_volume_snapshots(docs: &BTreeMap<String, Doc>, target: &str) -> Option<Value> {
    let (path, query) = split_query(target);
    let volume_path = path.strip_suffix("/snapshots")?;
    if !custom_volume_document(volume_path) {
        return None;
    }
    let query_suffix = query.map_or_else(String::new, |q| format!("?{q}"));
    let volume_key = format!("{volume_path}{query_suffix}");
    let prefix = format!("{path}/");
    let urls: Vec<String> = docs
        .keys()
        .filter_map(|key| {
            let (doc_path, doc_query) = split_query(key);
            if doc_query != query {
                return None;
            }
            let segment = doc_path.strip_prefix(&prefix)?;
            (!segment.is_empty() && !segment.contains('/')).then(|| doc_path.to_owned())
        })
        .collect();
    if docs.contains_key(&volume_key) || !urls.is_empty() {
        Some(json!(urls))
    } else {
        None
    }
}

/// Lists stored custom volume URLs for `GET /1.0/storage-pools/<pool>/volumes/custom`.
fn list_custom_volumes(docs: &BTreeMap<String, Doc>, target: &str) -> Option<Value> {
    let (path, query) = split_query(target);
    if !custom_volume_collection(path) {
        return None;
    }
    let prefix = format!("{path}/");
    let urls: Vec<String> = docs
        .keys()
        .filter_map(|key| {
            let (doc_path, doc_query) = split_query(key);
            if doc_query != query {
                return None;
            }
            let segment = doc_path.strip_prefix(&prefix)?;
            if segment.is_empty() {
                return None;
            }
            Some(doc_path.to_owned())
        })
        .collect();
    Some(json!(urls))
}

/// `/1.0/instances/<instance>/snapshots`, the collection a snapshot create posts to.
fn instance_snapshot_collection(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/1.0/instances/") else {
        return false;
    };
    let Some((instance, after)) = rest.split_once('/') else {
        return false;
    };
    !instance.is_empty() && !instance.contains('/') && after == "snapshots"
}

/// Incus 7.0.2's snapshot handler: `PathUnescape`, then `QueryUnescape` (`+` becomes a space only on the second).
fn unescape_snapshot(segment: &str) -> Option<String> {
    let once = percent_decode(segment)?;
    query_unescape(&once)
}

/// Percent-decodes one path segment, as `PathUnescape` does. A literal `+` stays.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))?;
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// `QueryUnescape`: a literal `+` is a space, then the percent escapes are decoded.
fn query_unescape(input: &str) -> Option<String> {
    percent_decode(&input.replace('+', " "))
}

fn not_found() -> FakeReply {
    FakeReply::sync(404, json!({"error": "not found"}), None)
}

/// The instance an exec request names: `/1.0/instances/<name>/exec`.
fn exec_target(target: &str) -> Option<&str> {
    let name = split_query(target)
        .0
        .strip_prefix("/1.0/instances/")?
        .strip_suffix("/exec")?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// The instance a state change names: `/1.0/instances/<name>/state`.
fn state_target(target: &str) -> Option<&str> {
    let name = split_query(target)
        .0
        .strip_prefix("/1.0/instances/")?
        .strip_suffix("/state")?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// The document of the instance `name` in the query of `target`.
fn instance_key(target: &str, name: &str) -> String {
    let query = split_query(target)
        .1
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    format!("/1.0/instances/{name}{query}")
}

/// Starts or stops an instance at once, as a finished Incus operation leaves it.
fn power(state: &mut State, target: &str, body: &Value) -> FakeReply {
    let key = instance_key(target, state_target(target).unwrap_or_default());
    let Some(doc) = state.docs.get_mut(&key) else {
        return not_found();
    };
    let status = match body["action"].as_str() {
        Some("start") => {
            if let Some(err) = state.fail_next_start.take() {
                return FakeReply::sync(500, json!({"error": err}), None);
            }
            "Running"
        }
        Some("stop") => "Stopped",
        _ => return FakeReply::sync(400, json!({"error": "action"}), None),
    };
    doc.body["status"] = json!(status);
    doc.version += 1;
    FakeReply::sync(200, Value::Null, None)
}

fn next_operation(state: &mut State, wait: Value) -> (String, String) {
    state.next_op += 1;
    let id = format!("00000000-0000-0000-0000-{:012x}", state.next_op);
    let operation = format!("/1.0/operations/{id}");
    state.docs.insert(
        format!("{operation}/wait"),
        Doc {
            body: wait,
            version: 1,
            etag: false,
            next_get: None,
        },
    );
    (id, operation)
}

/// Answers an exec of a running instance with the test's handler, behind four websockets.
fn exec(state: &mut State, target: &str, body: &Value) -> FakeReply {
    let name = exec_target(target).unwrap_or_default().to_owned();
    let running = state
        .docs
        .get(&instance_key(target, &name))
        .is_some_and(|doc| doc.body["status"] == "Running");
    let Some(handler) = state.exec.clone().filter(|_| running) else {
        return FakeReply::sync(400, json!({"error": "Instance is not running"}), None);
    };
    let argv: Vec<String> = body["command"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part.as_str().map(str::to_owned))
        .collect();
    let timed_out = state
        .timeout_next_exec_argv0
        .as_deref()
        .is_some_and(|want| argv.first().map(String::as_str) == Some(want));
    if timed_out {
        state.timeout_next_exec_argv0 = None;
    }
    let reply = if timed_out {
        ExecReply {
            code: 0,
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    } else {
        (handler.0)(&name, &argv)
    };
    if !timed_out && reply.code == 0 {
        rename_guest_file(state, target, &name, &argv);
    }
    let wait_body = if timed_out {
        json!({"status": "Running", "status_code": 103})
    } else {
        json!({"status": "Success", "status_code": 200, "metadata": {"return": reply.code}})
    };
    let (id, operation) = next_operation(state, wait_body);
    if state.mute_next_exec_argv0.is_some() && state.mute_next_exec_argv0.as_ref() == argv.first() {
        state.mute_next_exec_argv0 = None;
        state.muted.push(id.clone());
    }
    let mut fds = serde_json::Map::new();
    for (fd, channel) in [
        ("control", Channel::Control),
        ("0", Channel::Stdin),
        ("1", Channel::Stdout),
        ("2", Channel::Stderr),
    ] {
        let secret = format!("s{}{}", state.next_op, fd.replace("control", "c"));
        fds.insert(fd.to_owned(), json!(secret));
        state.sockets.insert(secret, (id.clone(), channel));
    }
    state.runs.insert(
        id,
        Run {
            instance: name,
            argv,
            reply,
            stdout: None,
            stderr: None,
        },
    );
    FakeReply::async_op(operation, json!({"metadata": {"fds": fds}}))
}

/// A successful `mv -f -T -- <from> <to>` in the instance `name` renames its guest file, as [`crate::Local::publish_file`]
/// relies on in a running instance.
fn rename_guest_file(state: &mut State, target: &str, name: &str, argv: &[String]) {
    let [mv, force, plain, dashes, from, to] = argv else {
        return;
    };
    if (mv.as_str(), force.as_str(), plain.as_str(), dashes.as_str()) != ("mv", "-f", "-T", "--") {
        return;
    }
    let query = split_query(target).1.unwrap_or_default();
    let url = |path: &str| {
        format!(
            "/1.0/instances/{name}/files?{query}&path={}",
            crate::exec::encoded(path)
        )
    };
    if let Some(file) = state.guest_files.remove(&url(from)) {
        state.guest_files.insert(url(to), file);
    }
}

/// Serves one exec websocket: standard input is read to its end, then both outputs are written and closed.
fn websocket(mut stream: UnixStream, target: &str, key: Option<String>, state: &Mutex<State>) {
    let secret = target.split("?secret=").nth(1).unwrap_or_default();
    let found = state.lock().expect("state").sockets.get(secret).cloned();
    let (Some((id, channel)), Some(key)) = (found, key) else {
        let _ = stream.write_all(b"HTTP/1.0 404 X\r\nContent-Length: 0\r\n\r\n");
        return;
    };
    if channel == Channel::Stdout && state.lock().expect("state").muted.contains(&id) {
        // Until the client gives up.
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
        return;
    }
    let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
    let _ = write!(
        stream,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let mut socket = WebSocket::from_raw_socket(stream, Role::Server, None);
    match channel {
        Channel::Control => while socket.read().is_ok() {},
        Channel::Stdout | Channel::Stderr => {
            let mut state = state.lock().expect("state");
            if let Some(run) = state.runs.get_mut(&id) {
                if channel == Channel::Stdout {
                    run.stdout = Some(socket);
                } else {
                    run.stderr = Some(socket);
                }
            }
        }
        Channel::Stdin => {
            let mut stdin_bytes = Vec::new();
            while let Ok(message) = socket.read() {
                match message {
                    Message::Binary(bytes) => stdin_bytes.extend_from_slice(&bytes),
                    Message::Text(_) | Message::Close(_) => break,
                    _ => {}
                }
            }
            // The command runs once both outputs are connected.
            for _ in 0..3000 {
                let mut held = state.lock().expect("state");
                let ready = held
                    .runs
                    .get(&id)
                    .is_some_and(|run| run.stdout.is_some() && run.stderr.is_some());
                if ready {
                    let run = held.runs.remove(&id).expect("a run");
                    held.exec_stdins.push((run.instance, run.argv, stdin_bytes));
                    drop(held);
                    for (socket, bytes) in [
                        (run.stdout, run.reply.stdout),
                        (run.stderr, run.reply.stderr),
                    ] {
                        let mut socket = socket.expect("an output socket");
                        if !bytes.is_empty() {
                            let _ = socket.send(Message::binary(bytes));
                        }
                        let _ = socket.close(None);
                        let _ = socket.flush();
                    }
                    return;
                }
                drop(held);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

/// Publishes a stopped instance as an image with its aliases, in one operation.
fn publish(state: &mut State, target: &str, body: &Value) -> FakeReply {
    let query = split_query(target)
        .1
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let name = body["source"]["name"].as_str().unwrap_or_default();
    let stopped = state
        .docs
        .get(&format!("/1.0/instances/{name}{query}"))
        .is_some_and(|doc| doc.body["status"] == "Stopped");
    if !stopped {
        return FakeReply::sync(400, json!({"error": "the instance must be stopped"}), None);
    }
    let fingerprint = format!(
        "{:x}",
        Sha256::digest(format!("{name}{query}#{}", state.next_op).as_bytes())
    );
    for alias in body["aliases"].as_array().into_iter().flatten() {
        let alias = alias["name"].as_str().unwrap_or_default();
        let key = format!("/1.0/images/aliases/{}{query}", encode(alias));
        if state.docs.contains_key(&key) {
            return FakeReply::sync(409, json!({"error": "alias exists"}), None);
        }
        state.docs.insert(
            key,
            Doc {
                body: json!({"name": alias, "target": fingerprint, "description": ""}),
                version: 1,
                etag: true,
                next_get: None,
            },
        );
    }
    state.docs.insert(
        format!("/1.0/images/{fingerprint}{query}"),
        Doc {
            body: json!({"fingerprint": fingerprint}),
            version: 1,
            etag: true,
            next_get: None,
        },
    );
    let wait = if state.publish_fails {
        json!({"status": "Failure", "status_code": 400, "err": "the answer was lost"})
    } else {
        json!({"status": "Success", "status_code": 200, "metadata": {"fingerprint": fingerprint}})
    };
    let (_, operation) = next_operation(state, wait);
    FakeReply::async_op(operation, json!({"status_code": 103}))
}

/// `GET /1.0/images?project=<p>&recursion=1` without a stored answer: every image of the project with the aliases that
/// target it.
fn list_images(docs: &BTreeMap<String, Doc>, target: &str) -> Option<Value> {
    let (path, query) = split_query(target);
    let project = query?.strip_suffix("&recursion=1")?;
    if path != "/1.0/images" {
        return None;
    }
    let suffix = format!("?{project}");
    let aliases: Vec<&Value> = docs
        .iter()
        .filter(|(key, _)| key.starts_with("/1.0/images/aliases/") && key.ends_with(&suffix))
        .map(|(_, doc)| &doc.body)
        .collect();
    let images = docs
        .iter()
        .filter_map(|(key, doc)| {
            let fingerprint = key.strip_prefix("/1.0/images/")?.strip_suffix(&suffix)?;
            (!fingerprint.contains('/')).then(|| {
                let names: Vec<Value> = aliases
                    .iter()
                    .filter(|alias| alias["target"] == fingerprint)
                    .map(|alias| json!({"name": alias["name"]}))
                    .collect();
                let mut image = doc.body.clone();
                image["aliases"] = names.into();
                image
            })
        })
        .collect();
    Some(Value::Array(images))
}

/// Answers one file request from the guest files, as Incus's file API does.
fn guest_file(state: &mut State, method: &str, target: &str, head: &str, body: &[u8]) -> Vec<u8> {
    let header = |name: &str| {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let ok = |file: &GuestFile, content: &[u8]| {
        let mut reply = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {}\r\nX-Incus-uid: {}\r\nX-Incus-gid: {}\r\nX-Incus-mode: {:04o}\r\nContent-Length: {}\r\n\r\n",
            file.kind, file.uid, file.gid, file.mode, content.len()
        )
        .into_bytes();
        reply.extend_from_slice(content);
        reply
    };
    let missing = b"HTTP/1.0 404 X\r\nContent-Length: 0\r\n\r\n".to_vec();
    let done = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec();
    match method {
        "HEAD" => state
            .guest_files
            .get(target)
            .map_or(missing, |file| ok(file, b"")),
        "GET" => state
            .guest_files
            .get(target)
            .map_or(missing, |file| ok(file, &file.content)),
        "DELETE" => match state.guest_files.remove(target) {
            Some(_) => done,
            None => missing,
        },
        "POST" => {
            let number = |name: &str, radix| {
                header(name)
                    .and_then(|value| u32::from_str_radix(&value, radix).ok())
                    .unwrap_or_default()
            };
            // An overwrite keeps the metadata of a file that exists.
            let file = state
                .guest_files
                .entry(target.to_owned())
                .or_insert_with(|| GuestFile {
                    kind: header("X-Incus-type").unwrap_or_else(|| "file".into()),
                    uid: number("X-Incus-uid", 10),
                    gid: number("X-Incus-gid", 10),
                    mode: number("X-Incus-mode", 8),
                    content: Vec::new(),
                });
            file.content = body.to_vec();
            done
        }
        _ => b"HTTP/1.0 405 X\r\nContent-Length: 0\r\n\r\n".to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::Local;

    #[test]
    fn dropping_unused_fake_releases_listener_state() {
        for _ in 0..20 {
            let fake = Fake::new();
            let state = Arc::clone(&fake.state);
            drop(fake);
            assert_eq!(Arc::strong_count(&state), 1, "listener still holds state");
        }
    }

    #[test]
    fn dropping_used_fake_records_no_extra_call() {
        let fake = Fake::new();
        fake.insert("/1.0/instances?project=default", json!([]));
        Local::at(&fake.socket())
            .instance_names("default", Instant::now() + Duration::from_secs(5))
            .expect("list instances on the fake");

        let state = Arc::clone(&fake.state);
        drop(fake);
        assert_eq!(state.lock().expect("state").calls.len(), 1);
    }
}

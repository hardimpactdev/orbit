//! A fake Incus for this crate's tests: one unix socket, one JSON document per request target.
//!
//! `GET` answers the document. `POST` to a collection stores the body at `<collection>/<name><query>`, and a profile
//! create records `project` from the query, as Incus does. `PUT` and `PATCH` replace the keys they carry, under the
//! `ETag` of the last read, and `PATCH` merges a `config` object (an empty value removes that key). A network `PATCH`
//! that omits `description` clears it, as Incus does when `networkPatch` delegates to `networkPut`. `DELETE` removes
//! the document. A write whose `If-Match` is not the current `ETag` answers 412 and changes nothing.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::read::encode;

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
}

/// The socket and the documents behind it. Dropping it closes the directory; the listener thread ends on the next accept.
#[derive(Debug)]
pub struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    state: Arc<Mutex<State>>,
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
        }));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        Self {
            _dir: dir,
            socket: socket.display().to_string(),
            state,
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
}

fn serve(mut stream: UnixStream, state: &Mutex<State>) {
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
    let reply = answer(&mut state, &method, &target, &body, if_match.as_deref());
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
            not_found()
        }
        "DELETE" => state
            .docs
            .remove(&canonical_target(target))
            .map_or_else(not_found, |_| FakeReply::sync(200, Value::Null, None)),
        "POST" => create(state, target, body),
        "PUT" | "PATCH" => write(state, method, target, body, if_match),
        _ => FakeReply::sync(400, json!({"error": "method"}), None),
    }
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
            .map_or_else(|| query.to_owned(), |project| format!("?project={project}"));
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
    if collection == "/1.0/instances" && body["source"]["type"] == "image" {
        stored["status"] = json!("Stopped");
        stored["config"]["volatile.base_image"] = body["source"]["fingerprint"].clone();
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
    let Some(doc) = state.docs.get(&target) else {
        return not_found();
    };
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

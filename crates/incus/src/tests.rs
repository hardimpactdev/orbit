//! `incus.instance.ensure` against a fake Incus that answers its REST API on a unix socket in a scratch folder.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

use super::instance::SOURCE_KEY;
use super::instance_ensure;

/// How the fake finishes a background operation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ops {
    Succeed,
    Fail,
    /// Still running when the wait ends.
    Hang,
}

#[derive(PartialEq, Eq)]
enum TransitionFault {
    None,
    StartDropsConfig,
    GracefulStopTimesOut,
}

struct State {
    /// `(project, name)` to `(status, recorded source)`.
    instances: BTreeMap<(String, String), (String, Option<String>)>,
    ops: Ops,
    /// A method and path prefix the fake answers with an Incus error.
    refuse: Option<String>,
    requests: Vec<String>,
    pending: Option<Pending>,
    /// Ephemeral instance names: a stop deletes them.
    ephemeral: BTreeSet<String>,
    /// Instance names to their expanded devices.
    devices: BTreeMap<String, Value>,
    /// Instance names to their own devices (when present, included as `devices` in GET metadata).
    own_devices: BTreeMap<String, Value>,
    /// A method and path prefix the fake answers slowly, a few bytes at a time.
    slow: Option<String>,
    /// A delete finds the instance already gone: the fake removes it and answers 404.
    gone_on_delete: bool,
    /// Instance names to their own configuration keys besides the recorded source.
    config: BTreeMap<String, BTreeMap<String, String>>,
    /// A `PATCH` succeeds but leaves the configuration as it was.
    patch_ignored: bool,
    /// The `If-Match` of each `PATCH`.
    if_match: Vec<Option<String>>,
    transition_fault: TransitionFault,
    /// Storage pool names to their metadata.
    pools: BTreeMap<String, Value>,
    /// An instance name and the number of its reads still answered: the read after them finds it gone.
    vanish: Option<(String, usize)>,
    /// A method and path prefix whose requests wait for each other: each answers once the barrier's parties all arrived.
    barrier: Option<(String, Arc<std::sync::Barrier>)>,
    /// Instance names to the number of `PATCH`es applied to them: an instance's `ETag` is `"t<1 + that number>"`. `None`
    /// when no answer carries an `ETag`.
    versions: Option<BTreeMap<String, u32>>,
}

/// What a background operation does to the fake when it finishes.
type Pending = Box<dyn FnOnce(&mut State) + Send>;

pub(super) struct Fake {
    _dir: tempfile::TempDir,
    pub(super) socket: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("unix.socket");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let mut instances = BTreeMap::new();
        instances.insert(
            ("seeds".to_owned(), "seed".to_owned()),
            ("Stopped".to_owned(), None),
        );
        let state = Arc::new(Mutex::new(State {
            instances,
            ops: Ops::Succeed,
            refuse: None,
            requests: Vec::new(),
            pending: None,
            ephemeral: BTreeSet::new(),
            devices: BTreeMap::new(),
            own_devices: BTreeMap::new(),
            slow: None,
            gone_on_delete: false,
            config: BTreeMap::new(),
            patch_ignored: false,
            if_match: Vec::new(),
            transition_fault: TransitionFault::None,
            pools: BTreeMap::new(),
            vanish: None,
            barrier: None,
            versions: Some(BTreeMap::new()),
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

    pub(super) fn with(&self, project: &str, name: &str, status: &str, source: Option<&str>) {
        self.state.lock().expect("state").instances.insert(
            (project.to_owned(), name.to_owned()),
            (status.to_owned(), source.map(str::to_owned)),
        );
    }

    pub(super) fn status(&self, project: &str, name: &str) -> Option<String> {
        self.state
            .lock()
            .expect("state")
            .instances
            .get(&(project.to_owned(), name.to_owned()))
            .map(|found| found.0.clone())
    }

    pub(super) fn changing(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|request| !request.starts_with("GET"))
            .cloned()
            .collect()
    }

    /// Every request the fake answered, as `<method> <target> <body>`.
    pub(super) fn requests(&self) -> Vec<String> {
        self.state.lock().expect("state").requests.clone()
    }

    /// Sets an instance's own config keys, such as a recorded id map.
    pub(super) fn config(&self, name: &str, config: &Value) {
        self.state
            .lock()
            .expect("state")
            .config
            .insert(name.to_owned(), strings(config));
    }

    /// Removes the instance once `reads` of its reads have been answered.
    pub(super) fn vanish(&self, name: &str, reads: usize) {
        self.state.lock().expect("state").vanish = Some((name.to_owned(), reads));
    }

    /// An instance's own config keys.
    pub(super) fn config_of(&self, name: &str) -> Value {
        json!(self
            .state
            .lock()
            .expect("state")
            .config
            .get(name)
            .cloned()
            .unwrap_or_default())
    }

    /// Sets an instance's expanded devices.
    pub(super) fn devices(&self, name: &str, devices: &Value) {
        self.state
            .lock()
            .expect("state")
            .devices
            .insert(name.to_owned(), devices.clone());
    }

    /// Holds each request that starts with `prefix` until `parties` of them arrived.
    pub(super) fn barrier(&self, prefix: &str, parties: usize) {
        self.state.lock().expect("state").barrier = Some((
            prefix.to_owned(),
            Arc::new(std::sync::Barrier::new(parties)),
        ));
    }

    /// Drops the `ETag` from every answer.
    pub(super) fn no_etags(&self) {
        self.state.lock().expect("state").versions = None;
    }

    /// Adds a storage pool.
    pub(super) fn pool(&self, name: &str, metadata: &Value) {
        self.state
            .lock()
            .expect("state")
            .pools
            .insert(name.to_owned(), metadata.clone());
    }

    pub(super) fn order(&self, extra: &Value) -> Value {
        let mut order = json!({"socket": self.socket, "project": "throwaway", "name": "copy-1", "timeout_seconds": 5});
        for (key, value) in extra.as_object().expect("an object") {
            order[key] = value.clone();
        }
        order
    }
}

pub(super) fn copy_order(fake: &Fake, state: &str) -> Value {
    fake.order(&json!({"state": state, "source": {"project": "seeds", "instance": "seed", "snapshot": "base"}, "profiles": ["default"]}))
}

fn serve(mut stream: UnixStream, state: &Mutex<State>) {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    let (head, body) = loop {
        let read = stream.read(&mut buffer).expect("a request");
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
            break (
                head,
                String::from_utf8(raw[split + 4..].to_vec()).expect("a UTF-8 body"),
            );
        }
    };
    let line = head.lines().next().expect("a request line");
    assert!(
        line.ends_with(" HTTP/1.0"),
        "one request per connection: {line}"
    );
    let mut parts = line.split(' ');
    let (method, target) = (
        parts.next().expect("a method"),
        parts.next().expect("a target"),
    );
    let body: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&body).expect("a JSON body")
    };
    let if_match = head
        .lines()
        .find_map(|line| line.strip_prefix("If-Match: "))
        .map(str::to_owned);
    if method == "PATCH" {
        state.lock().expect("state").if_match.push(if_match.clone());
    }
    let waits = state
        .lock()
        .expect("state")
        .barrier
        .as_ref()
        .filter(|(prefix, _)| format!("{method} {target}").starts_with(prefix.as_str()))
        .map(|(_, barrier)| Arc::clone(barrier));
    if let Some(barrier) = waits {
        barrier.wait();
    }
    let (code, envelope) = answer(
        &mut state.lock().expect("state"),
        method,
        target,
        &body,
        if_match.as_deref(),
    );
    // An instance's answer carries its own `ETag`, which each applied `PATCH` changes; any other answer `"t1"`.
    let etag = {
        let state = state.lock().expect("state");
        let path = target.split_once('?').map_or(target, |(path, _)| path);
        let instance = path
            .strip_prefix("/1.0/instances/")
            .filter(|name| !name.contains('/'));
        if state.versions.is_some() {
            format!(
                "ETag: {}\r\n",
                instance.map_or_else(|| "\"t1\"".to_owned(), |name| etag(&state, name))
            )
        } else {
            String::new()
        }
    };
    let slow = state
        .lock()
        .expect("state")
        .slow
        .as_ref()
        .is_some_and(|slow| format!("{method} {target}").starts_with(slow.as_str()));
    let text = envelope.to_string();
    let reply = format!(
        "HTTP/1.0 {code} X\r\nContent-Type: application/json\r\n{etag}Content-Length: {}\r\n\r\n{text}",
        text.len()
    );
    if slow {
        // Each fragment comes well within an idle read timeout, but the whole answer outlasts a 1 s order.
        for fragment in reply.as_bytes().chunks(16) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            if stream.write_all(fragment).is_err() {
                return;
            }
        }
        return;
    }
    let _ = stream.write_all(reply.as_bytes());
}

fn sync(metadata: &Value) -> (u16, Value) {
    (
        200,
        json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": metadata}),
    )
}

fn error(code: u16, message: &str) -> (u16, Value) {
    (
        code,
        json!({"type": "error", "error": message, "error_code": code}),
    )
}

/// The `ETag` of an instance: `"t1"` until a `PATCH` is applied to it.
fn etag(state: &State, name: &str) -> String {
    format!(
        "\"t{}\"",
        1 + state
            .versions
            .as_ref()
            .and_then(|versions| versions.get(name))
            .copied()
            .unwrap_or(0)
    )
}

/// A refused request, or a read that finds a vanishing instance gone.
fn before(state: &mut State, method: &str, target: &str) -> Option<(u16, Value)> {
    if state
        .refuse
        .as_ref()
        .is_some_and(|refused| format!("{method} {target}").starts_with(refused.as_str()))
    {
        return Some(error(500, "refused"));
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let name = path
        .strip_prefix("/1.0/instances/")
        .filter(|name| !name.contains('/'))?
        .to_owned();
    if let Some((vanishing, reads)) = state
        .vanish
        .as_mut()
        .filter(|(vanishing, _)| *vanishing == name && method == "GET")
    {
        if *reads == 0 {
            let gone = vanishing.clone();
            state.instances.retain(|(_, instance), _| *instance != gone);
            return Some(error(404, "Instance not found"));
        }
        *reads -= 1;
    }
    None
}

/// Merges the given keys into the instance's own, as Incus's `PATCH` does, unless the fake ignores it. An `If-Match` that is
/// not the instance's `ETag` fails with 412 and changes nothing.
fn patch(state: &mut State, name: &str, body: &Value, if_match: Option<&str>) -> (u16, Value) {
    if if_match.is_some_and(|tag| tag != etag(state, name)) {
        return error(412, "Precondition Failed");
    }
    if !state.patch_ignored {
        state
            .config
            .entry(name.to_owned())
            .or_default()
            .extend(strings(&body["config"]));
        if let Some(versions) = state.versions.as_mut() {
            *versions.entry(name.to_owned()).or_default() += 1;
        }
    }
    sync(&json!({}))
}

/// A configuration as the fake keeps it: each string key but the recorded source.
fn strings(config: &Value) -> BTreeMap<String, String> {
    config
        .as_object()
        .expect("a config")
        .iter()
        .filter(|(key, _)| key.as_str() != SOURCE_KEY)
        .map(|(key, value)| (key.clone(), value.as_str().expect("a string").to_owned()))
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "The fixture implements the Incus requests used by the instance tests"
)]
fn answer(
    state: &mut State,
    method: &str,
    target: &str,
    body: &Value,
    if_match: Option<&str>,
) -> (u16, Value) {
    state.requests.push(format!("{method} {target} {body}"));
    if let Some(reply) = before(state, method, target) {
        return reply;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let project = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("project="))
        .unwrap_or("default")
        .to_owned();
    let segments: Vec<&str> = path.trim_start_matches("/1.0/").split('/').collect();
    let accepted = (
        202,
        json!({"type": "async", "status": "Operation created", "status_code": 100, "operation": "/1.0/operations/op-1"}),
    );
    match (method, segments.as_slice()) {
        ("GET", ["operations", _, "wait"]) => {
            let status = match state.ops {
                Ops::Succeed => "Success",
                Ops::Fail => "Failure",
                Ops::Hang => "Running",
            };
            if state.ops == Ops::Succeed {
                if let Some(pending) = state.pending.take() {
                    pending(state);
                }
            }
            sync(
                &json!({"id": "op-1", "status": status, "err": if status == "Failure" { "boom" } else { "" }}),
            )
        }
        ("GET", ["instances", "seed", "snapshots", "base"]) if project == "seeds" => sync(
            &json!({"name": "base", "profiles": ["base-profile", "extra-profile"],
                "config": {"security.idmap.isolated": "true"}}),
        ),
        ("GET", ["instances", _, "snapshots", _]) => error(404, "Not Found"),
        ("GET", ["instances", name]) => match state.instances.get(&(project, (*name).to_owned())) {
            Some((status, source)) => {
                let mut config = json!(state.config.get(*name).cloned().unwrap_or_default());
                if let Some(source) = source {
                    config[SOURCE_KEY] = json!(source);
                }
                let ephemeral = state.ephemeral.contains(*name);
                let devices = state.devices.get(*name).cloned().unwrap_or_else(
                    || json!({"root": {"type": "disk", "path": "/", "pool": "default"}}),
                );
                let mut doc = json!({"name": name, "type": "container", "status": status, "config": config, "ephemeral": ephemeral, "expanded_devices": devices});
                if let Some(own) = state.own_devices.get(*name) {
                    doc["devices"] = own.clone();
                }
                sync(&doc)
            }
            None => error(404, "Instance not found"),
        },
        ("GET", ["storage-pools", name]) => state
            .pools
            .get(*name)
            .map_or_else(|| error(404, "Storage pool not found"), sync),
        ("POST", ["instances"]) => {
            let name = body["name"].as_str().expect("a name").to_owned();
            let source = body["config"][SOURCE_KEY].as_str().map(str::to_owned);
            state
                .config
                .entry(name.clone())
                .or_default()
                .extend(strings(&body["config"]));
            state.pending = Some(Box::new(move |state: &mut State| {
                state
                    .instances
                    .insert((project, name), ("Stopped".to_owned(), source));
            }));
            accepted
        }
        ("PUT", ["instances", name, "state"]) => {
            if body["action"] == "stop"
                && body["force"] == false
                && state.transition_fault == TransitionFault::GracefulStopTimesOut
            {
                return error(500, "graceful shutdown timed out");
            }
            let key = (project, (*name).to_owned());
            let status = if body["action"] == "start" {
                "Running"
            } else {
                "Stopped"
            };
            state.pending = Some(Box::new(move |state: &mut State| {
                if status == "Running"
                    && state.transition_fault == TransitionFault::StartDropsConfig
                {
                    state.config.remove(&key.1);
                }
                if status == "Stopped" && state.ephemeral.contains(&key.1) {
                    state.instances.remove(&key);
                } else if let Some(found) = state.instances.get_mut(&key) {
                    status.clone_into(&mut found.0);
                }
            }));
            accepted
        }
        ("PATCH", ["instances", name]) => patch(state, name, body, if_match),
        ("DELETE", ["instances", name]) => {
            let key = (project, (*name).to_owned());
            if state.gone_on_delete {
                state.instances.remove(&key);
                return error(404, "Instance not found");
            }
            if state
                .instances
                .get(&key)
                .is_some_and(|found| found.0 != "Stopped")
            {
                return error(400, "Instance is running");
            }
            state.pending = Some(Box::new(move |state: &mut State| {
                state.instances.remove(&key);
            }));
            accepted
        }
        _ => error(404, "not found"),
    }
}

#[test]
fn copies_a_snapshot_and_starts_it_then_a_repeat_changes_nothing() {
    let fake = Fake::new();
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(2)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    let changing = fake.changing();
    assert_eq!(changing.len(), 2, "{changing:?}");
    let copy: Value =
        serde_json::from_str(changing[0].splitn(3, ' ').nth(2).expect("a body")).expect("JSON");
    assert!(
        changing[0].starts_with("POST /1.0/instances?project=throwaway "),
        "{changing:?}"
    );
    assert_eq!(
        copy["source"],
        json!({"type": "copy", "source": "seed/base", "project": "seeds"})
    );
    assert_eq!(copy["profiles"], json!(["default"]));
    assert_eq!(copy["config"][SOURCE_KEY], "seeds/seed/base");
    assert!(
        changing[1].starts_with("PUT /1.0/instances/copy-1/state?project=throwaway "),
        "{changing:?}"
    );

    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(0)
    );
    assert_eq!(fake.changing().len(), 2, "a repeat sends no change");
}

#[test]
fn copies_a_snapshot_stopped() {
    let fake = Fake::new();
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "stopped")),
        Ok(1)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "stopped")),
        Ok(0)
    );
}

#[test]
fn starts_and_stops_an_existing_instance() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "running"}))),
        Ok(1)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "running"}))),
        Ok(0)
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "stopped"}))),
        Ok(1)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "stopped"}))),
        Ok(0)
    );
    let changing = fake.changing();
    assert!(
        changing[1].contains(r#""action":"stop""#)
            && changing[1].contains(r#""force":false"#)
            && changing[1].contains(r#""timeout":"#),
        "{changing:?}"
    );
}

#[test]
fn a_graceful_stop_timeout_forces_the_instance_off() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", None);
    fake.state.lock().expect("state").transition_fault = TransitionFault::GracefulStopTimesOut;
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "stopped"}))),
        Ok(1)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
    let requests = fake.changing();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains(r#""force":false"#));
    assert!(requests[1].contains(r#""force":true"#));
}

#[test]
fn removes_exactly_the_named_instance() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    fake.with("throwaway", "copy-2", "Stopped", None);
    fake.with("other", "copy-1", "Stopped", None);
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"}))),
        Ok(1)
    );
    assert_eq!(fake.status("throwaway", "copy-1"), None);
    assert_eq!(
        fake.status("throwaway", "copy-2").as_deref(),
        Some("Stopped")
    );
    assert_eq!(fake.status("other", "copy-1").as_deref(), Some("Stopped"));
    assert_eq!(
        fake.changing(),
        vec!["DELETE /1.0/instances/copy-1?project=throwaway null".to_owned()]
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"}))),
        Ok(0)
    );
}

#[test]
fn removes_a_running_instance_only_with_force() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", None);
    let refused = incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"})))
        .expect_err("a running instance needs force");
    assert_eq!(refused.code, "incus.instance_running");
    assert!(fake.changing().is_empty(), "a refusal changes nothing");
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "absent", "force": true}))
        ),
        Ok(2)
    );
    assert_eq!(fake.status("throwaway", "copy-1"), None);
    assert!(
        fake.changing()[0].contains(r#""force":true"#),
        "{:?}",
        fake.changing()
    );
}

#[test]
fn refuses_an_existing_instance_from_another_source() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", Some("seeds/seed/older"));
    let refused =
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")).expect_err("another source");
    assert_eq!(refused.code, "incus.source_conflict");
    fake.with("throwaway", "copy-1", "Running", None);
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running"))
            .expect_err("no recorded source")
            .code,
        "incus.source_conflict"
    );
    assert!(fake.changing().is_empty(), "a refusal changes nothing");
}

#[test]
fn refuses_a_missing_instance_or_snapshot() {
    let fake = Fake::new();
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "running"})))
            .expect_err("no source")
            .code,
        "incus.instance_missing"
    );
    let order = fake.order(&json!({"state": "running", "source": {"project": "seeds", "instance": "seed", "snapshot": "gone"}, "profiles": ["default"]}));
    assert_eq!(
        incus_fixture!(instance_ensure, &order)
            .expect_err("no snapshot")
            .code,
        "incus.source_missing"
    );
    assert!(fake.changing().is_empty(), "a refusal changes nothing");
}

#[test]
fn fails_on_api_errors_and_failed_operations() {
    let fake = Fake::new();
    fake.state.lock().expect("state").refuse = Some("POST /1.0/instances".to_owned());
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running"))
            .expect_err("refused")
            .code,
        "incus.api_failed"
    );
    fake.state.lock().expect("state").refuse = Some("GET /1.0/instances/copy-1".to_owned());
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running"))
            .expect_err("refused read")
            .code,
        "incus.api_failed"
    );
    let mut state = fake.state.lock().expect("state");
    state.refuse = None;
    state.ops = Ops::Fail;
    drop(state);
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running"))
            .expect_err("failed")
            .code,
        "incus.operation_failed"
    );
    let missing = incus_fixture!(
        instance_ensure,
        &json!({"socket": "/nonexistent/unix.socket", "project": "p", "name": "c", "state": "running", "timeout_seconds": 1}),
    );
    assert_eq!(missing.expect_err("no socket").code, "incus.api_failed");
}

#[test]
fn fails_an_operation_that_outlasts_the_budget() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    fake.state.lock().expect("state").ops = Ops::Hang;
    let started = Instant::now();
    let failed = incus_fixture!(
        instance_ensure,
        &fake.order(&json!({"state": "running", "timeout_seconds": 1}))
    )
    .expect_err("timeout");
    assert_eq!(failed.code, "incus.operation_timeout");
    assert!(started.elapsed().as_secs() < 5, "bounded by the budget");
    let wait = fake
        .state
        .lock()
        .expect("state")
        .requests
        .iter()
        .find(|request| request.contains("/wait?"))
        .cloned();
    assert!(
        wait.is_some_and(|wait| wait.starts_with("GET /1.0/operations/op-1/wait?timeout=1 ")),
        "the wait carries the budget"
    );
}

#[test]
fn fails_a_socket_that_never_answers_within_the_budget() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let socket = dir.path().join("unix.socket");
    let listener = UnixListener::bind(&socket).expect("a silent socket");
    let started = Instant::now();
    let order = json!({"socket": socket.display().to_string(), "project": "p", "name": "c", "state": "running", "timeout_seconds": 1});
    assert_eq!(
        incus_fixture!(instance_ensure, &order)
            .expect_err("silent")
            .code,
        "incus.operation_timeout"
    );
    assert!(started.elapsed().as_secs() < 5, "bounded by the budget");
    drop(listener);
}

#[test]
fn refuses_input_outside_its_shape() {
    let fake = Fake::new();
    let base = fake.order(&json!({"state": "running"}));
    let cases = [
        json!({"command": "incus delete --all"}),
        json!({"argv": ["incus", "delete"]}),
        json!({"name": "*"}),
        json!({"name": "copy-*"}),
        json!({"name": "../x"}),
        json!({"project": "a/b"}),
        json!({"project": ""}),
        json!({"state": "frozen"}),
        json!({"timeout_seconds": 0}),
        json!({"timeout_seconds": 601}),
        json!({"socket": "relative.socket"}),
        json!({"socket": "/a/../b"}),
        json!({"source": {"project": "seeds", "instance": "seed", "snapshot": "base"}}),
        json!({"source": {"project": "seeds", "instance": "seed", "snapshot": "base"}, "profiles": []}),
        json!({"source": {"project": "seeds", "instance": "seed", "snapshot": "*"}, "profiles": ["default"]}),
        json!({"source": {"project": "seeds", "instance": "seed", "snapshot": "base", "extra": 1}, "profiles": ["default"]}),
        json!({"state": "absent", "source": {"project": "seeds", "instance": "seed", "snapshot": "base"}, "profiles": ["default"]}),
        json!({"profiles": ["default"]}),
    ];
    for case in cases {
        let mut order = base.clone();
        for (key, value) in case.as_object().expect("an object") {
            order[key] = value.clone();
        }
        assert_eq!(
            incus_fixture!(instance_ensure, &order)
                .expect_err("refused")
                .code,
            "incus.input_invalid",
            "{case}"
        );
    }
    assert!(
        fake.state.lock().expect("state").requests.is_empty(),
        "a refused input sends nothing"
    );
}

#[test]
fn refuses_to_remove_an_instance_that_attaches_a_custom_volume() {
    let fake = Fake::new();
    let devices = json!({
        "root": {"type": "disk", "path": "/", "pool": "default"},
        "data": {"type": "disk", "path": "/data", "pool": "default", "source": "data", "dependent": "true"},
    });
    for status in ["Stopped", "Running"] {
        fake.with("throwaway", "copy-1", status, None);
        fake.state
            .lock()
            .expect("state")
            .devices
            .insert("copy-1".to_owned(), devices.clone());
        for force in [false, true] {
            let refused = incus_fixture!(
                instance_ensure,
                &fake.order(&json!({"state": "absent", "force": force}))
            )
            .expect_err("a volume is attached");
            assert_eq!(
                refused.code, "incus.instance_volumes_attached",
                "{status} force={force}"
            );
            assert!(
                refused.detail.contains("default/data"),
                "{}",
                refused.detail
            );
        }
        assert!(
            fake.changing().is_empty(),
            "neither the stop nor the delete runs: {:?}",
            fake.changing()
        );
        assert_eq!(fake.status("throwaway", "copy-1").as_deref(), Some(status));
    }
    // A host folder (no pool) and the root disk (no source) are not separate volumes.
    let mut state = fake.state.lock().expect("state");
    state.devices.insert(
        "copy-1".to_owned(),
        json!({"root": {"type": "disk", "path": "/", "pool": "default"}, "host": {"type": "disk", "path": "/host", "source": "/srv"}}),
    );
    drop(state);
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "absent", "force": true}))
        ),
        Ok(2)
    );
}

#[test]
fn allows_removing_instance_with_non_dependent_profile_volume_but_still_refuses_own_or_dependent() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    {
        let mut state = fake.state.lock().expect("state");
        // Own custom volume still blocks deletion.
        state.own_devices.insert(
            "copy-1".to_owned(),
            json!({"shared": {"type": "disk", "path": "/srv/shared", "pool": "default", "source": "inst-shared"}}),
        );
        state.devices.insert(
            "copy-1".to_owned(),
            json!({
                "root": {"type": "disk", "path": "/", "pool": "default"},
                "shared": {"type": "disk", "path": "/srv/shared", "pool": "default", "source": "inst-shared"},
                "pkg-cache": {"type": "disk", "path": "/srv/orbit-cache", "pool": "default", "source": "orbit-pkg-cache"},
            }),
        );
    }
    let refused = incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"})))
        .expect_err("own volume blocks deletion");
    assert_eq!(refused.code, "incus.instance_volumes_attached");
    assert!(refused.detail.contains("default/inst-shared"));

    {
        let mut state = fake.state.lock().expect("state");
        // Profile-inherited dependent custom volume still blocks deletion.
        state.own_devices.insert("copy-1".to_owned(), json!({}));
        state.devices.insert(
            "copy-1".to_owned(),
            json!({
                "root": {"type": "disk", "path": "/", "pool": "default"},
                "dep": {"type": "disk", "path": "/data", "pool": "default", "source": "data", "dependent": "true"},
            }),
        );
    }
    let refused = incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"})))
        .expect_err("dependent profile volume blocks deletion");
    assert_eq!(refused.code, "incus.instance_volumes_attached");
    assert!(refused.detail.contains("default/data"));

    {
        let mut state = fake.state.lock().expect("state");
        // Profile-inherited non-dependent shared cache volume allows deletion.
        state.own_devices.insert("copy-1".to_owned(), json!({}));
        state.devices.insert(
            "copy-1".to_owned(),
            json!({
                "root": {"type": "disk", "path": "/", "pool": "default"},
                "pkg-cache": {"type": "disk", "path": "/srv/orbit-cache", "pool": "default", "source": "orbit-pkg-cache"},
            }),
        );
    }
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"}))),
        Ok(1)
    );
}

#[test]
fn refuses_to_stop_an_ephemeral_instance() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", None);
    fake.state
        .lock()
        .expect("state")
        .ephemeral
        .insert("copy-1".to_owned());
    for force in [false, true] {
        let refused = incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "stopped", "force": force}))
        )
        .expect_err("ephemeral");
        assert_eq!(refused.code, "incus.instance_ephemeral");
    }
    assert!(
        fake.changing().is_empty(),
        "no stop runs: {:?}",
        fake.changing()
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
}

#[test]
fn removes_an_ephemeral_instance_whose_stop_deleted_it() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Running", None);
    fake.state
        .lock()
        .expect("state")
        .ephemeral
        .insert("copy-1".to_owned());
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "absent", "force": true}))
        ),
        Ok(1)
    );
    assert_eq!(fake.status("throwaway", "copy-1"), None);
    let changing = fake.changing();
    assert_eq!(
        changing.len(),
        1,
        "the stop removed it, so no delete runs: {changing:?}"
    );
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "absent", "force": true}))
        ),
        Ok(0)
    );
}

#[test]
fn a_delete_that_finds_the_instance_gone_is_absent() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    // Something else removes the instance between the read and the delete: Incus answers the delete 404.
    fake.state.lock().expect("state").gone_on_delete = true;
    assert_eq!(
        incus_fixture!(instance_ensure, &fake.order(&json!({"state": "absent"}))),
        Ok(1)
    );
    assert_eq!(fake.status("throwaway", "copy-1"), None);
}

#[test]
fn a_slow_fragmented_operation_wait_fails_at_the_deadline() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    fake.state.lock().expect("state").slow = Some("GET /1.0/operations/".to_owned());
    let started = Instant::now();
    let failed = incus_fixture!(
        instance_ensure,
        &fake.order(&json!({"state": "running", "timeout_seconds": 1}))
    )
    .expect_err("past the deadline");
    assert_eq!(failed.code, "incus.operation_timeout");
    assert!(
        started.elapsed().as_millis() < 1400,
        "the whole order ends at its deadline: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_slow_fragmented_absence_read_fails_at_the_deadline() {
    let fake = Fake::new();
    fake.state.lock().expect("state").slow = Some("GET /1.0/instances/copy-1".to_owned());
    let started = Instant::now();
    let failed = incus_fixture!(
        instance_ensure,
        &fake.order(&json!({"state": "absent", "timeout_seconds": 1}))
    )
    .expect_err("past the deadline");
    assert_eq!(failed.code, "incus.operation_timeout");
    assert!(
        started.elapsed().as_millis() < 1400,
        "the whole order ends at its deadline: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_forced_stop_stops_a_frozen_instance_and_nothing_else_leaves_frozen() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Frozen", None);
    // Without force, and for `running`, a frozen instance stays refused as before, and nothing changes.
    for order in [
        json!({"state": "stopped"}),
        json!({"state": "running"}),
        json!({"state": "running", "force": true}),
    ] {
        let refused = incus_fixture!(instance_ensure, &fake.order(&order)).expect_err("frozen");
        assert_eq!(refused.code, "incus.instance_state_unsupported", "{order}");
    }
    assert!(
        fake.changing().is_empty(),
        "a refusal changes nothing: {:?}",
        fake.changing()
    );
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "stopped", "force": true}))
        ),
        Ok(1)
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
    assert_eq!(
        fake.changing(),
        vec![
            r#"PUT /1.0/instances/copy-1/state?project=throwaway {"action":"stop","force":true}"#
                .to_owned()
        ]
    );
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &fake.order(&json!({"state": "stopped", "force": true}))
        ),
        Ok(0)
    );
}

#[test]
fn refuses_a_forced_stop_of_a_frozen_ephemeral_instance() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Frozen", None);
    fake.state
        .lock()
        .expect("state")
        .ephemeral
        .insert("copy-1".to_owned());
    let refused = incus_fixture!(
        instance_ensure,
        &fake.order(&json!({"state": "stopped", "force": true}))
    )
    .expect_err("ephemeral");
    assert_eq!(refused.code, "incus.instance_ephemeral");
    // Without force it stays the refusal it was.
    let refused = incus_fixture!(instance_ensure, &fake.order(&json!({"state": "stopped"})))
        .expect_err("frozen");
    assert_eq!(refused.code, "incus.instance_state_unsupported");
    assert!(
        fake.changing().is_empty(),
        "no stop runs: {:?}",
        fake.changing()
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Frozen")
    );
}

/// Moves the fake's socket to `<root>/var/lib/incus/unix.socket`, Incus's own layout inside an instance's root.
fn socket_into_root(fake: &Fake) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a root");
    std::fs::create_dir_all(root.path().join("var/lib/incus")).expect("the folders");
    std::fs::rename(&fake.socket, root.path().join("var/lib/incus/unix.socket"))
        .expect("the socket moved");
    root
}

#[test]
fn socket_root_converges_through_the_socket_inside_the_root_as_a_plain_socket_does() {
    let plain = Fake::new();
    plain.with("throwaway", "copy-1", "Stopped", None);
    assert_eq!(
        incus_fixture!(instance_ensure, &plain.order(&json!({"state": "running"}))),
        Ok(1)
    );
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    let root = socket_into_root(&fake);
    let order = fake.order(&json!({"state": "running", "socket_root": root.path().display().to_string(), "socket": "/var/lib/incus/unix.socket"}));
    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(1));
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    assert_eq!(
        parsed(&fake),
        parsed(&plain),
        "the same requests as through a plain socket"
    );
    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(0));
}

/// Each request the fake received as its method, its target and its body as JSON.
fn parsed(fake: &Fake) -> Vec<(String, String, Value)> {
    fake.state
        .lock()
        .expect("state")
        .requests
        .iter()
        .map(|request| {
            let mut parts = request.splitn(3, ' ');
            let method = parts.next().expect("a method").to_owned();
            let target = parts.next().expect("a target").to_owned();
            let body = serde_json::from_str(parts.next().expect("a body")).expect("a JSON body");
            (method, target, body)
        })
        .collect()
}

#[test]
fn socket_root_without_socket_takes_the_default_socket_inside_the_root() {
    let plain = Fake::new();
    plain.with("throwaway", "copy-1", "Stopped", None);
    assert_eq!(
        incus_fixture!(instance_ensure, &plain.order(&json!({"state": "running"}))),
        Ok(1)
    );
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    let root = socket_into_root(&fake);
    let mut order =
        fake.order(&json!({"state": "running", "socket_root": root.path().display().to_string()}));
    order.as_object_mut().expect("an object").remove("socket");
    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(1));
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    assert_eq!(parsed(&fake), parsed(&plain));
}

#[test]
fn a_null_socket_without_socket_root_is_still_the_default_socket() {
    // Main took `"socket": null` as the default socket; only a root makes it a refusal. Nothing connects: the order passes its
    // socket check and stops at a budget of 0, and the selection is read from the client without a request.
    let order = json!({"socket": null, "project": "throwaway", "name": "copy-1", "state": "running", "timeout_seconds": 0});
    let failure = incus_fixture!(instance_ensure, &order).expect_err("the budget refuses");
    assert_eq!(
        (failure.code, failure.detail.as_str()),
        ("incus.input_invalid", "timeout_seconds")
    );
    let socket = super::instance::rooted_socket(&super::instance::Socket::Null, None)
        .expect("a null socket without a root");
    let client = super::instance::client(socket, None, 1).expect("a client");
    assert_eq!(client.socket(), std::path::Path::new(super::DEFAULT_SOCKET));
}

#[test]
#[should_panic(expected = "a test reached the default socket")]
fn no_test_can_reach_the_default_socket() {
    let client = super::instance::client(None, None, 1).expect("a client");
    let _ = client.request("GET", "/1.0", None);
}

#[test]
fn socket_root_never_follows_a_link_out_of_the_root() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", None);
    let outside = socket_into_root(&fake);
    let root = tempfile::tempdir().expect("a root");
    std::fs::create_dir_all(root.path().join("var/lib")).expect("the folders");
    std::os::unix::fs::symlink(
        outside.path().join("var/lib/incus"),
        root.path().join("var/lib/incus"),
    )
    .expect("the link");
    let order = fake.order(&json!({"state": "running", "socket_root": root.path().display().to_string(), "socket": "/var/lib/incus/unix.socket"}));
    assert_eq!(
        incus_fixture!(instance_ensure, &order)
            .expect_err("refused")
            .code,
        "incus.api_failed"
    );
    assert!(
        fake.state.lock().expect("state").requests.is_empty(),
        "nothing reached the socket outside the root"
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Stopped")
    );
}

#[test]
fn socket_root_refuses_a_path_that_is_not_plain_or_not_a_folder() {
    let fake = Fake::new();
    let base = fake.order(&json!({"state": "running"}));
    for case in [
        json!({"socket_root": "relative"}),
        json!({"socket_root": "/a/../b"}),
        json!({"socket_root": "/a/.."}),
        json!({"socket_root": ["/a"]}),
        json!({"socket_root": null}),
        json!({"socket_root": 7}),
        json!({"socket_root": "/a", "socket": null}),
        json!({"socket_root": "/a", "socket": "/a//unix.socket"}),
    ] {
        let mut order = base.clone();
        for (key, value) in case.as_object().expect("an object") {
            order[key] = value.clone();
        }
        assert_eq!(
            incus_fixture!(instance_ensure, &order)
                .expect_err("refused")
                .code,
            "incus.input_invalid",
            "{case}"
        );
    }
    let mut order = base;
    order["socket_root"] = json!("/nonexistent-root-of-this-test");
    assert_eq!(
        incus_fixture!(instance_ensure, &order)
            .expect_err("refused")
            .code,
        "incus.api_failed"
    );
    assert!(
        fake.state.lock().expect("state").requests.is_empty(),
        "a refused input sends nothing"
    );
}

fn config_order(fake: &Fake, state: &str, config: &Value) -> Value {
    let mut order = copy_order(fake, state);
    order["config"] = config.clone();
    order
}

fn requests(fake: &Fake) -> Vec<String> {
    fake.state.lock().expect("state").requests.clone()
}

/// Each recorded request as its method and target, and its body parsed: a JSON value compares the same whatever key order
/// `serde_json` keeps, sorted or with `preserve_order`.
fn bodies(requests: &[String]) -> Vec<(String, Value)> {
    requests
        .iter()
        .map(|request| {
            let mut parts = request.splitn(3, ' ');
            let line = format!(
                "{} {}",
                parts.next().expect("a method"),
                parts.next().expect("a target")
            );
            (
                line,
                serde_json::from_str(parts.next().expect("a body")).expect("a JSON body"),
            )
        })
        .collect()
}

/// One expected request: its method and target, and its body.
fn request(line: &str, body: Value) -> (String, Value) {
    (line.to_owned(), body)
}

#[test]
fn a_copy_takes_its_own_devices_in_its_create() {
    let fake = Fake::new();
    let nic = json!({"type": "nic", "network": "br0", "security.acls": "guard,own"});
    let mut order = copy_order(&fake, "stopped");
    order["devices"] = json!({"eth0": nic});
    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(1));
    let post = bodies(&requests(&fake))
        .into_iter()
        .find(|r| r.0.starts_with("POST /1.0/instances?"))
        .expect("the copy's create")
        .1;
    assert_eq!(post["devices"], json!({"eth0": nic}));

    for devices in [
        json!({"eth0": {"network": "br0"}}),
        json!({"eth0": {"type": "nic", "network": " br0"}}),
        json!({"../x": {"type": "nic"}}),
    ] {
        let mut bad = copy_order(&fake, "stopped");
        bad["devices"] = devices;
        assert_eq!(
            incus_fixture!(instance_ensure, &bad).map_err(|f| f.code),
            Err("incus.input_invalid")
        );
    }
    let mut sourceless = fake.order(&json!({"state": "stopped", "devices": {"eth0": nic}}));
    sourceless["profiles"] = json!(["default"]);
    assert_eq!(
        incus_fixture!(instance_ensure, &sourceless).map_err(|f| f.code),
        Err("incus.input_invalid")
    );
}

#[test]
fn without_config_a_copy_sends_the_same_requests_as_before() {
    let fake = Fake::new();
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(2)
    );
    let post = json!({"name": "copy-1", "type": "container", "profiles": ["default"], "config": {SOURCE_KEY: "seeds/seed/base"},
        "source": {"type": "copy", "source": "seed/base", "project": "seeds"}});
    assert_eq!(
        bodies(&requests(&fake)),
        [
            request("GET /1.0/instances/copy-1?project=throwaway", Value::Null),
            request(
                "GET /1.0/instances/seed/snapshots/base?project=seeds",
                Value::Null
            ),
            request("GET /1.0/instances/seed?project=seeds", Value::Null),
            request("POST /1.0/instances?project=throwaway", post),
            request("GET /1.0/operations/op-1/wait?timeout=4", Value::Null),
            request("GET /1.0/instances/copy-1?project=throwaway", Value::Null),
            request(
                "PUT /1.0/instances/copy-1/state?project=throwaway",
                json!({"action": "start", "force": false})
            ),
            request("GET /1.0/operations/op-1/wait?timeout=4", Value::Null),
            request("GET /1.0/instances/copy-1?project=throwaway", Value::Null),
        ]
    );
    // An existing copy is never patched without `config`, whatever keys it holds.
    fake.state.lock().expect("state").config.insert(
        "copy-1".to_owned(),
        BTreeMap::from([("limits.memory".to_owned(), "1GiB".to_owned())]),
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(0)
    );
    assert!(
        fake.changing()
            .iter()
            .all(|request| !request.starts_with("PATCH")),
        "{:?}",
        fake.changing()
    );
}

#[test]
fn copy_inherits_exact_snapshot_profiles_and_isolation() {
    let fake = Fake::new();
    let mut order = copy_order(&fake, "stopped");
    order.as_object_mut().unwrap().remove("profiles");
    order["inherit_snapshot_settings"] = json!(true);

    assert_eq!(incus_fixture!(instance_ensure, &order), Ok(1));
    let requests = fake.requests();
    let copy = requests
        .iter()
        .find_map(|line| line.strip_prefix("POST /1.0/instances?project=throwaway "))
        .unwrap();
    let body: Value = serde_json::from_str(copy).unwrap();
    assert_eq!(body["profiles"], json!(["base-profile", "extra-profile"]));
    assert_eq!(body["config"]["security.idmap.isolated"], "true");
}

#[test]
fn config_is_set_in_the_copys_create_and_a_repeat_changes_nothing() {
    let fake = Fake::new();
    let config = json!({"limits.cpu": "2", "limits.memory": "4GiB", "boot.autostart": "false"});
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "running", &config)),
        Ok(2)
    );
    let changing = fake.changing();
    assert_eq!(
        changing.len(),
        2,
        "the copy and the start, no PATCH: {changing:?}"
    );
    let post: Value =
        serde_json::from_str(changing[0].splitn(3, ' ').nth(2).expect("a body")).expect("JSON");
    assert_eq!(
        post["config"],
        json!({SOURCE_KEY: "seeds/seed/base", "limits.cpu": "2", "limits.memory": "4GiB", "boot.autostart": "false"})
    );
    assert_eq!(
        fake.status("throwaway", "copy-1").as_deref(),
        Some("Running")
    );
    let before = fake.changing().len();
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "running", &config)),
        Ok(0)
    );
    assert_eq!(fake.changing().len(), before, "a repeat writes nothing");
}

#[test]
fn config_converges_an_existing_copy_with_one_patch_under_the_etag_it_read() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
    // As a real copy: other keys of its own, which the PATCH leaves as they are.
    fake.state.lock().expect("state").config.insert(
        "copy-1".to_owned(),
        BTreeMap::from([
            ("limits.memory".to_owned(), "2GiB".to_owned()),
            ("volatile.uuid".to_owned(), "u".to_owned()),
            ("raw.idmap".to_owned(), "both 1000 1000".to_owned()),
        ]),
    );
    let config = json!({"limits.memory": "4GiB", "limits.processes": "4096"});
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "running", &config)),
        Ok(2),
        "the PATCH and the start"
    );
    let changing = fake.changing();
    assert_eq!(
        bodies(&changing[..1]),
        [request(
            "PATCH /1.0/instances/copy-1?project=throwaway",
            json!({"config": config})
        )]
    );
    assert!(
        changing[1].starts_with("PUT /1.0/instances/copy-1/state"),
        "the config converges before the start: {changing:?}"
    );
    assert_eq!(
        fake.state.lock().expect("state").if_match,
        [Some("\"t1\"".to_owned())]
    );
    assert_eq!(
        fake.state.lock().expect("state").config["copy-1"],
        BTreeMap::from([
            ("limits.memory".to_owned(), "4GiB".to_owned()),
            ("limits.processes".to_owned(), "4096".to_owned()),
            ("raw.idmap".to_owned(), "both 1000 1000".to_owned()),
            ("volatile.uuid".to_owned(), "u".to_owned()),
        ])
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "running", &config)),
        Ok(0)
    );
    assert_eq!(fake.changing().len(), 2, "a repeat writes nothing");
}

#[test]
fn config_that_does_not_read_back_fails_readback_mismatch() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
    fake.state.lock().expect("state").patch_ignored = true;
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &config_order(&fake, "stopped", &json!({"limits.cpu": "2"}))
        )
        .map_err(|failure| failure.code),
        Err("incus.readback_mismatch")
    );
}

#[test]
fn config_on_a_copy_from_another_source_refuses_before_any_write() {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/other"));
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &config_order(&fake, "stopped", &json!({"limits.cpu": "2"}))
        )
        .map_err(|failure| failure.code),
        Err("incus.source_conflict")
    );
    assert!(fake.changing().is_empty(), "a refusal changes nothing");
}

#[test]
fn config_refuses_its_input_before_any_request() {
    let fake = Fake::new();
    for config in [
        json!({SOURCE_KEY: "seeds/seed/base"}),
        json!({"volatile.uuid": "u"}),
        json!({"volatile.idmap.next": "[]"}),
        json!({"limits.memory": ""}),
        json!({"": "v"}),
        json!({"limits.memory": 4}),
        json!(null),
        json!(["limits.memory"]),
        // Each admitted key takes only its grammar.
        json!({"limits.cpu": "0"}),
        json!({"limits.cpu": "4 "}),
        json!({"limits.cpu": "1-2"}),
        json!({"limits.memory": "8GB"}),
        json!({"limits.memory": "50%"}),
        json!({"limits.memory.swap": "true"}),
        json!({"limits.processes": "-1"}),
        json!({"boot.autostart": "yes"}),
        json!({"environment.NO_PROXY": "a, b"}),
        json!({"environment.NO_PROXY": "a,,b"}),
        json!({"environment.no_proxy": "a\nb"}),
    ] {
        assert_eq!(
            incus_fixture!(instance_ensure, &config_order(&fake, "running", &config))
                .map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{config}"
        );
    }
    // `config` only comes with `source`: not alone, and never with `absent`, which takes no source.
    for state in ["running", "stopped", "absent"] {
        let order = fake.order(&json!({"state": state, "config": {"limits.cpu": "2"}}));
        assert_eq!(
            incus_fixture!(instance_ensure, &order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{state}"
        );
    }
    assert!(
        requests(&fake).is_empty(),
        "no request before the input is valid"
    );
}

#[test]
fn config_changes_nothing_when_the_order_refuses_its_state() {
    let config = json!({"limits.memory": "4GiB"});
    // A running ephemeral copy ordered stopped, a frozen one ordered running, and a frozen ephemeral one ordered a forced stop.
    for (status, ephemeral, state, force, code) in [
        (
            "Running",
            true,
            "stopped",
            false,
            "incus.instance_ephemeral",
        ),
        (
            "Frozen",
            false,
            "running",
            false,
            "incus.instance_state_unsupported",
        ),
        (
            "Frozen",
            false,
            "stopped",
            false,
            "incus.instance_state_unsupported",
        ),
        ("Frozen", true, "stopped", true, "incus.instance_ephemeral"),
    ] {
        let fake = Fake::new();
        fake.with("throwaway", "copy-1", status, Some("seeds/seed/base"));
        if ephemeral {
            fake.state
                .lock()
                .expect("state")
                .ephemeral
                .insert("copy-1".to_owned());
        }
        let mut order = config_order(&fake, state, &config);
        order["force"] = json!(force);
        assert_eq!(
            incus_fixture!(instance_ensure, &order).map_err(|failure| failure.code),
            Err(code),
            "{status} {state}"
        );
        assert!(
            fake.changing().is_empty(),
            "a refused order changes nothing: {:?}",
            fake.changing()
        );
    }
}

#[test]
fn config_takes_each_admitted_key_with_its_grammar_and_reads_it_back() {
    let config = json!({
        "limits.cpu": "4", "limits.memory": "8GiB", "limits.memory.swap": "12GiB", "limits.processes": "4096", "boot.autostart": "false",
        "environment.NO_PROXY": "localhost,127.0.0.1,::1,.example,10.45.0.0/24", "environment.no_proxy": "localhost,127.0.0.1,::1,.example,10.45.0.0/24",
    });
    let fake = Fake::new();
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "stopped", &config)),
        Ok(1)
    );
    let post: Value =
        serde_json::from_str(fake.changing()[0].splitn(3, ' ').nth(2).expect("a body"))
            .expect("JSON");
    for (key, value) in config.as_object().expect("a map") {
        assert_eq!(&post["config"][key], value, "{key} goes as given");
    }
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "stopped", &config)),
        Ok(0),
        "each reads back exactly"
    );
    // On an existing copy, the same entries go in one PATCH and read back.
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "stopped", &config)),
        Ok(1)
    );
    assert_eq!(
        bodies(&fake.changing()),
        [request(
            "PATCH /1.0/instances/copy-1?project=throwaway",
            json!({"config": config})
        )]
    );
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "stopped", &config)),
        Ok(0)
    );
}

/// One key that grants a privilege, reaches the host or is not on the list, refused before any request.
fn refuses_key(key: &str, value: &str) {
    let fake = Fake::new();
    fake.with("throwaway", "copy-1", "Stopped", Some("seeds/seed/base"));
    let mut config = serde_json::Map::new();
    config.insert(key.to_owned(), json!(value));
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &config_order(&fake, "stopped", &Value::Object(config))
        )
        .map_err(|failure| failure.code),
        Err("incus.input_invalid"),
        "{key}={value}"
    );
    assert!(
        requests(&fake).is_empty(),
        "{key}: no request before the input is valid"
    );
}

#[test]
fn config_refuses_security_privileged() {
    refuses_key("security.privileged", "true");
}

#[test]
fn config_refuses_security_nesting() {
    refuses_key("security.nesting", "true");
}

#[test]
fn config_refuses_raw_idmap() {
    refuses_key("raw.idmap", "both 1000 1000");
}

#[test]
fn config_refuses_raw_lxc_with_any_value() {
    for value in [
        "lxc.hook.pre-start = /bin/sh -c id",
        "lxc.apparmor.profile=unconfined",
        "x",
    ] {
        refuses_key("raw.lxc", value);
    }
}

#[test]
fn config_refuses_raw_apparmor() {
    refuses_key("raw.apparmor", "capability,");
}

#[test]
fn config_refuses_raw_seccomp() {
    refuses_key("raw.seccomp", "2\nallowlist");
}

#[test]
fn config_refuses_raw_qemu() {
    refuses_key("raw.qemu", "-device x");
}

#[test]
fn config_refuses_linux_kernel_modules() {
    refuses_key("linux.kernel_modules", "overlay");
}

#[test]
fn config_refuses_security_syscalls() {
    for key in [
        "security.syscalls.intercept.mknod",
        "security.syscalls.intercept.setxattr",
        "security.syscalls.deny_default",
    ] {
        refuses_key(key, "true");
    }
}

#[test]
fn config_refuses_security_idmap() {
    refuses_key("security.idmap.isolated", "false");
    refuses_key("security.idmap.size", "65536");
}

#[test]
fn config_refuses_an_unknown_key() {
    for key in [
        "user.seed_take",
        "environment.PATH",
        "limits.cpu.allowance",
        "cloud-init.user-data",
        "Limits.cpu",
    ] {
        refuses_key(key, "1");
    }
}

#[test]
fn config_lost_by_the_start_fails_the_final_read_back() {
    let fake = Fake::new();
    fake.state.lock().expect("state").transition_fault = TransitionFault::StartDropsConfig;
    assert_eq!(
        incus_fixture!(
            instance_ensure,
            &config_order(&fake, "running", &json!({"limits.cpu": "2"}))
        )
        .map_err(|failure| failure.code),
        Err("incus.readback_mismatch")
    );
    // Without config the same start reads back as ordered.
    let fake = Fake::new();
    fake.state.lock().expect("state").transition_fault = TransitionFault::StartDropsConfig;
    assert_eq!(
        incus_fixture!(instance_ensure, &copy_order(&fake, "running")),
        Ok(2)
    );
}

#[test]
fn a_copy_takes_an_isolated_id_map_in_its_create() {
    let fake = Fake::new();
    let config = json!({"security.idmap.isolated": "true"});
    assert_eq!(
        incus_fixture!(instance_ensure, &config_order(&fake, "stopped", &config)),
        Ok(1)
    );
    let changing = fake.changing();
    let post: Value =
        serde_json::from_str(changing[0].splitn(3, ' ').nth(2).expect("a body")).expect("JSON");
    assert_eq!(post["config"]["security.idmap.isolated"], "true");
}

//! The docker primitives against a fake Docker Engine that answers its API on a unix socket in a scratch folder.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{container_ensure, container_restart, Attempt};

#[derive(Clone)]
struct Container {
    id: String,
    status: String,
    started_at: String,
    auto_remove: bool,
    volumes: Vec<String>,
}

#[derive(Default)]
struct State {
    containers: BTreeMap<String, Container>,
    /// The volumes Docker holds, whether a container uses them or not.
    volumes: Vec<String>,
    requests: Vec<String>,
    runs: u32,
    /// A restart that Docker accepts but that starts no new run.
    stuck: bool,
    /// A start or stop that Docker answers 304, as a container already in that state.
    already: bool,
}

struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    state: Arc<Mutex<State>>,
}

impl Fake {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("docker.sock");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let state = Arc::new(Mutex::new(State::default()));
        let shared = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                serve(stream, &shared);
            }
        });
        Self { _dir: dir, socket: socket.display().to_string(), state }
    }

    fn with(&self, name: &str, id: &str, status: &str) {
        self.state.lock().expect("state").containers.insert(
            name.to_owned(),
            Container {
                id: id.to_owned(),
                status: status.to_owned(),
                started_at: "2026-11-28T10:00:00.5Z".to_owned(),
                auto_remove: false,
                volumes: Vec::new(),
            },
        );
    }

    fn change(&self, name: &str, change: impl FnOnce(&mut Container)) {
        change(self.state.lock().expect("state").containers.get_mut(name).expect("a container"));
    }

    fn status(&self, name: &str) -> Option<String> {
        self.state.lock().expect("state").containers.get(name).map(|found| found.status.clone())
    }

    fn changing(&self) -> Vec<String> {
        self.state.lock().expect("state").requests.iter().filter(|request| !request.starts_with("GET")).cloned().collect()
    }

    fn order(&self, extra: &Value) -> Value {
        let mut order = json!({"socket": self.socket, "name": "web-1", "timeout_seconds": 3, "stop_seconds": 1});
        for (key, value) in extra.as_object().expect("an object") {
            order[key] = value.clone();
        }
        order
    }
}

fn serve(mut stream: UnixStream, state: &Arc<Mutex<State>>) {
    let mut raw = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
        }
    }
    let line = String::from_utf8_lossy(&raw).lines().next().unwrap_or_default().to_owned();
    let mut parts = line.split(' ');
    let (method, target) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
    let (status, body) = answer(&mut state.lock().expect("state"), &method, &target);
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let _ = stream.write_all(format!("HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
}

fn answer(state: &mut State, method: &str, target: &str) -> (u16, Option<Value>) {
    state.requests.push(format!("{method} {target}"));
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let rest = path.strip_prefix("/containers/").unwrap_or_default();
    let (reference, verb) = rest.split_once('/').unwrap_or((rest, ""));
    // Docker resolves a name, a full ID or an ID prefix.
    let Some(name) = state
        .containers
        .iter()
        .find(|(name, found)| *name == reference || found.id.starts_with(reference))
        .map(|(name, _)| name.clone())
    else {
        return (404, Some(json!({"message": "No such container"})));
    };
    match (method, verb) {
        ("GET", "json") => {
            let found = &state.containers[&name];
            (
                200,
                Some(json!({"Id": found.id, "Name": format!("/{name}"), "State": {"Status": found.status, "StartedAt": found.started_at},
                    "HostConfig": {"AutoRemove": found.auto_remove}})),
            )
        }
        ("POST", "start" | "stop" | "restart") => {
            let (stuck, already) = (state.stuck, state.already);
            state.runs += 1;
            let runs = state.runs;
            let found = state.containers.get_mut(&name).expect("found");
            let status = if verb == "stop" { "exited" } else { "running" };
            found.status = status.to_owned();
            if already {
                return (304, None);
            }
            if verb != "stop" && !stuck {
                found.started_at = format!("2026-11-28T11:00:{runs:02}Z");
            }
            (204, None)
        }
        ("DELETE", "") => {
            if state.containers[&name].status == "running" && !query.contains("force=true") {
                return (409, Some(json!({"message": "running"})));
            }
            let removed = state.containers.remove(&name).expect("found");
            if query.contains("v=true") {
                state.volumes.retain(|volume| !removed.volumes.contains(volume));
            }
            (204, None)
        }
        _ => (400, None),
    }
}

/// A journal for one order: what `record` wrote, and how often.
#[derive(Default)]
struct Journal {
    notes: RefCell<Vec<Value>>,
}

impl Journal {
    fn restart(&self, order: &Value) -> Result<super::Restart, &'static str> {
        let recorded = self.notes.borrow().last().cloned();
        // A journal that holds a note hands the order back as a recovered repeat; an empty one runs it fresh.
        let attempt = recorded.as_ref().map_or(Attempt::Fresh, |note| Attempt::Recovered(Some(note)));
        container_restart(order, attempt, &|note| {
            self.notes.borrow_mut().push(note.clone());
            Ok(())
        })
        .map_err(|failure| failure.code)
    }
}

#[test]
fn ensure_starts_and_stops_by_id_and_a_repeat_answers_zero() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    assert_eq!(container_ensure(&fake.order(&json!({"state": "running"}))), Ok(1));
    assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    assert_eq!(container_ensure(&fake.order(&json!({"state": "running"}))), Ok(0));
    assert_eq!(container_ensure(&fake.order(&json!({"state": "stopped"}))), Ok(1));
    assert_eq!(container_ensure(&fake.order(&json!({"state": "stopped"}))), Ok(0));
    assert_eq!(fake.changing(), ["POST /containers/abc123/start", "POST /containers/abc123/stop?t=1"]);
}

#[test]
fn docker_already_in_that_state_answers_zero_changes_and_is_still_read_back() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    fake.state.lock().expect("state").already = true;
    assert_eq!(container_ensure(&fake.order(&json!({"state": "running"}))), Ok(0));
    assert_eq!(fake.changing(), ["POST /containers/abc123/start"]);
    let reads = fake.state.lock().expect("state").requests.iter().filter(|request| request.starts_with("GET")).count();
    assert_eq!(reads, 2, "the read before and the read-back after the 304");
}

#[test]
fn an_auto_remove_container_is_never_started_stopped_or_restarted() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.change("web-1", |container| container.auto_remove = true);
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(code(fake.order(&json!({"state": "stopped"}))), Err("docker.container_auto_remove"));
    assert_eq!(Journal::default().restart(&fake.order(&json!({}))).map(|_| ()), Err("docker.container_auto_remove"));
    // Nor deleted: for every status, with or without `force`.
    for status in ["running", "exited", "created", "paused"] {
        fake.change("web-1", |container| container.status = status.to_owned());
        assert_eq!(code(fake.order(&json!({"state": "absent"}))), Err("docker.container_auto_remove"), "{status}");
        assert_eq!(code(fake.order(&json!({"state": "absent", "force": true}))), Err("docker.container_auto_remove"), "{status}");
    }
    fake.change("web-1", |container| container.status = "exited".to_owned());
    assert_eq!(code(fake.order(&json!({"state": "running"}))), Err("docker.container_auto_remove"));
    assert_eq!(fake.changing(), Vec::<String>::new());
    assert_eq!(fake.status("web-1").as_deref(), Some("exited"));
}

#[test]
fn ensure_never_creates_and_refuses_unsupported_states() {
    let fake = Fake::new();
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(code(fake.order(&json!({"state": "running"}))), Err("docker.container_missing"));
    fake.with("web-1", "abc123", "paused");
    assert_eq!(code(fake.order(&json!({"state": "stopped"}))), Err("docker.container_state_unsupported"));
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn absent_deletes_exactly_that_container_and_never_its_volumes() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.with("web-10", "abd999", "exited");
    fake.change("web-1", |container| container.volumes = vec!["data".to_owned()]);
    fake.state.lock().expect("state").volumes = vec!["data".to_owned()];
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(code(fake.order(&json!({"state": "absent"}))), Err("docker.container_running"));
    assert_eq!(code(fake.order(&json!({"state": "absent", "force": true}))), Ok(1));
    assert_eq!(code(fake.order(&json!({"state": "absent"}))), Ok(0));
    assert_eq!(fake.status("web-10").as_deref(), Some("exited"));
    assert_eq!(fake.state.lock().expect("state").volumes, ["data"]);
    assert_eq!(fake.changing(), ["DELETE /containers/abc123?v=false&force=true"]);
    // The input has no volume field at all.
    assert_eq!(code(fake.order(&json!({"state": "absent", "remove_volumes": true}))), Err("docker.input_invalid"));
}

#[test]
fn an_answer_for_another_name_is_refused() {
    let fake = Fake::new();
    // `abc` is no container name, but Docker resolves it as the ID prefix of web-1.
    fake.with("web-1", "abc123", "running");
    let order = fake.order(&json!({"name": "abc", "state": "absent", "force": true}));
    assert_eq!(container_ensure(&order).map_err(|failure| failure.code), Err("docker.api_failed"));
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn the_input_is_typed_and_refuses_wildcards_and_commands() {
    let fake = Fake::new();
    for order in [
        fake.order(&json!({"state": "running", "name": "web-*"})),
        fake.order(&json!({"state": "running", "name": "../x"})),
        fake.order(&json!({"state": "running", "command": ["sh"]})),
        fake.order(&json!({"state": "running", "socket": "relative.sock"})),
        fake.order(&json!({"state": "running", "timeout_seconds": 0})),
        fake.order(&json!({"state": "running", "stop_seconds": 3})),
        fake.order(&json!({"state": "created"})),
    ] {
        assert_eq!(container_ensure(&order).map_err(|failure| failure.code), Err("docker.input_invalid"), "{order}");
    }
    assert_eq!(Journal::default().restart(&fake.order(&json!({"image": "redis"}))).map(|_| ()), Err("docker.input_invalid"));
    assert_eq!(fake.state.lock().expect("state").requests, Vec::<String>::new());
}

#[test]
fn restart_runs_once_per_order_and_a_repeat_reads_back_a_newer_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let journal = Journal::default();
    let first = journal.restart(&fake.order(&json!({}))).expect("a restart");
    assert_eq!(first.restarted, "now");
    assert_eq!(*journal.notes.borrow(), [json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.5Z"})]);
    // A repeat of the same order finds its record and never restarts again.
    let replay = journal.restart(&fake.order(&json!({}))).expect("a repeat");
    assert_eq!((replay.restarted, replay.started_at), ("recovered", first.started_at));
    assert_eq!(journal.notes.borrow().len(), 1);
    // Another order has no record, so it restarts again.
    assert_eq!(Journal::default().restart(&fake.order(&json!({}))).expect("a restart").restarted, "now");
    assert_eq!(fake.changing(), ["POST /containers/abc123/restart?t=1", "POST /containers/abc123/restart?t=1"]);
}

#[test]
fn recovered_needs_a_run_newer_than_the_recorded_one() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    // The record holds a run later than the container's: an older run never proves the restart.
    let journal = Journal::default();
    journal.notes.borrow_mut().push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.51Z"}));
    assert_eq!(journal.restart(&fake.order(&json!({"timeout_seconds": 2}))).map(|_| ()), Err("docker.restart_unresolved"));
    // A shorter fraction is not an earlier run: .5 is .500000000.
    let same = Journal::default();
    same.notes.borrow_mut().push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.500Z"}));
    assert_eq!(same.restart(&fake.order(&json!({"timeout_seconds": 2}))).map(|_| ()), Err("docker.restart_unresolved"));
    let older = Journal::default();
    older.notes.borrow_mut().push(json!({"id": "abc123", "started_at": "2026-11-28T10:00:00.49Z"}));
    assert_eq!(older.restart(&fake.order(&json!({}))).map(|restart| restart.restarted), Ok("recovered"));
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn an_incomplete_record_refuses_and_neither_restarts_nor_proves_one() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    for record in [json!({}), json!({"id": "abc123"}), json!({"started_at": "2026-11-28T09:00:00Z"}), json!({"id": "abc123", "started_at": "soon"}), json!("abc123")] {
        let journal = Journal::default();
        journal.notes.borrow_mut().push(record.clone());
        assert_eq!(journal.restart(&fake.order(&json!({}))).map(|_| ()), Err("docker.record_invalid"), "{record}");
    }
    // A record that cannot be journaled stops the restart before Docker is called.
    let refused = container_restart(&fake.order(&json!({})), Attempt::Fresh, &|_| Err("disk full".to_owned())).map_err(|failure| failure.code);
    assert_eq!(refused, Err("docker.record_failed"));
    // A recovered order whose record is missing never restarts: only a fresh order may.
    let recovered = container_restart(&fake.order(&json!({})), Attempt::Recovered(None), &|_| Ok(())).map_err(|failure| failure.code);
    assert_eq!(recovered, Err("docker.restart_unresolved"));
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn restart_fails_without_a_new_run_within_the_budget() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").stuck = true;
    let journal = Journal::default();
    let order = fake.order(&json!({"timeout_seconds": 2}));
    assert_eq!(journal.restart(&order).map(|_| ()), Err("docker.restart_unverified"));
    assert_eq!(journal.restart(&order).map(|_| ()), Err("docker.restart_unresolved"));
    assert_eq!(fake.changing().len(), 1);
    assert_eq!(Journal::default().restart(&fake.order(&json!({"name": "web-2"}))).map(|_| ()), Err("docker.container_missing"));
}

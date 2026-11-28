//! The docker primitives against a fake Docker Engine that answers its API on a unix socket in a scratch folder.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{container_ensure, container_restart, Attempts};

#[derive(Clone)]
struct Container {
    id: String,
    status: String,
    started_at: String,
}

#[derive(Default)]
struct State {
    containers: BTreeMap<String, Container>,
    requests: Vec<String>,
    runs: u32,
    /// A restart that Docker accepts but that starts no new run.
    stuck: bool,
}

struct Fake {
    dir: tempfile::TempDir,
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
        Self {
            dir,
            socket: socket.display().to_string(),
            state,
        }
    }

    fn with(&self, name: &str, id: &str, status: &str) {
        self.state.lock().expect("state").containers.insert(
            name.to_owned(),
            Container {
                id: id.to_owned(),
                status: status.to_owned(),
                started_at: "2026-11-28T10:00:00Z".to_owned(),
            },
        );
    }

    fn status(&self, name: &str) -> Option<String> {
        self.state
            .lock()
            .expect("state")
            .containers
            .get(name)
            .map(|found| found.status.clone())
    }

    fn changing(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("state")
            .requests
            .iter()
            .filter(|request| !request.starts_with("GET"))
            .cloned()
            .collect()
    }

    fn order(&self, extra: &Value) -> Value {
        let mut order = json!({"socket": self.socket, "name": "web-1", "timeout_seconds": 3, "stop_seconds": 1});
        for (key, value) in extra.as_object().expect("an object") {
            order[key] = value.clone();
        }
        order
    }

    fn records(&self) -> Attempts {
        Attempts::at(self.dir.path().join("records"))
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
    let line = String::from_utf8_lossy(&raw)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let mut parts = line.split(' ');
    let (method, target) = (
        parts.next().unwrap_or_default().to_owned(),
        parts.next().unwrap_or_default().to_owned(),
    );
    let (status, body) = answer(&mut state.lock().expect("state"), &method, &target);
    let body = body.map(|body| body.to_string()).unwrap_or_default();
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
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
                Some(
                    json!({"Id": found.id, "Name": format!("/{name}"), "State": {"Status": found.status, "StartedAt": found.started_at}}),
                ),
            )
        }
        ("POST", "start" | "stop" | "restart") => {
            let stuck = state.stuck;
            state.runs += 1;
            let runs = state.runs;
            let found = state.containers.get_mut(&name).expect("found");
            let status = if verb == "stop" { "exited" } else { "running" };
            if found.status == status && verb != "restart" {
                return (304, None);
            }
            found.status = status.to_owned();
            if verb != "stop" && !stuck {
                found.started_at = format!("2026-11-28T11:00:{runs:02}Z");
            }
            (204, None)
        }
        ("DELETE", "") => {
            if state.containers[&name].status == "running" && !query.contains("force=true") {
                return (409, Some(json!({"message": "running"})));
            }
            state.containers.remove(&name);
            (204, None)
        }
        _ => (400, None),
    }
}

#[test]
fn ensure_starts_and_stops_by_id_and_a_repeat_answers_zero() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "exited");
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "running"}))),
        Ok(1)
    );
    assert_eq!(fake.status("web-1").as_deref(), Some("running"));
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "running"}))),
        Ok(0)
    );
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "stopped"}))),
        Ok(1)
    );
    assert_eq!(
        container_ensure(&fake.order(&json!({"state": "stopped"}))),
        Ok(0)
    );
    assert_eq!(
        fake.changing(),
        [
            "POST /containers/abc123/start",
            "POST /containers/abc123/stop?t=1"
        ]
    );
}

#[test]
fn ensure_never_creates_and_refuses_unsupported_states() {
    let fake = Fake::new();
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(
        code(fake.order(&json!({"state": "running"}))),
        Err("docker.container_missing")
    );
    fake.with("web-1", "abc123", "paused");
    assert_eq!(
        code(fake.order(&json!({"state": "stopped"}))),
        Err("docker.container_state_unsupported")
    );
    assert_eq!(fake.changing(), Vec::<String>::new());
}

#[test]
fn absent_deletes_exactly_that_container_and_volumes_only_on_request() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.with("web-10", "abd999", "exited");
    let code = |order: Value| container_ensure(&order).map_err(|failure| failure.code);
    assert_eq!(
        code(fake.order(&json!({"state": "absent"}))),
        Err("docker.container_running")
    );
    assert_eq!(
        code(fake.order(&json!({"state": "absent", "force": true}))),
        Ok(1)
    );
    assert_eq!(code(fake.order(&json!({"state": "absent"}))), Ok(0));
    assert_eq!(fake.status("web-10").as_deref(), Some("exited"));
    assert_eq!(
        code(fake.order(&json!({"name": "web-10", "state": "absent", "remove_volumes": true}))),
        Ok(1)
    );
    assert_eq!(
        fake.changing(),
        [
            "DELETE /containers/abc123?v=false&force=true",
            "DELETE /containers/abd999?v=true&force=false"
        ]
    );
}

#[test]
fn an_answer_for_another_name_is_refused() {
    let fake = Fake::new();
    // `abc` is no container name, but Docker resolves it as the ID prefix of web-1.
    fake.with("web-1", "abc123", "running");
    let order = fake.order(&json!({"name": "abc", "state": "absent", "force": true}));
    assert_eq!(
        container_ensure(&order).map_err(|failure| failure.code),
        Err("docker.api_failed")
    );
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
        fake.order(&json!({"state": "stopped", "remove_volumes": true})),
        fake.order(&json!({"state": "created"})),
    ] {
        assert_eq!(
            container_ensure(&order).map_err(|failure| failure.code),
            Err("docker.input_invalid"),
            "{order}"
        );
    }
    let restart = fake.order(&json!({"image": "redis"}));
    assert_eq!(
        container_restart(&restart, "7-restart", &fake.records()).map_err(|failure| failure.code),
        Err("docker.input_invalid")
    );
    assert_eq!(
        container_restart(&fake.order(&json!({})), "../x", &fake.records())
            .map_err(|failure| failure.code),
        Err("docker.input_invalid")
    );
    assert_eq!(fake.state.lock().expect("state").requests, Vec::<String>::new());
}

#[test]
fn restart_runs_once_per_order_and_reads_back_a_new_run() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    let records = fake.records();
    let first =
        container_restart(&fake.order(&json!({})), "7-restart", &records).expect("a restart");
    assert_eq!(first.restarted, "now");
    assert_ne!(first.started_at, "2026-11-28T10:00:00Z");
    assert_eq!(
        records.recorded("7-restart").as_deref(),
        Some("abc123\n2026-11-28T10:00:00Z")
    );
    // A replay of the same order finds its record and never restarts again.
    let replay =
        container_restart(&fake.order(&json!({})), "7-restart", &records).expect("a replay");
    assert_eq!(
        (replay.restarted, replay.started_at),
        ("recovered", first.started_at)
    );
    // Another order restarts again.
    assert_eq!(
        container_restart(&fake.order(&json!({})), "8-restart", &records)
            .expect("a restart")
            .restarted,
        "now"
    );
    assert_eq!(
        fake.changing(),
        [
            "POST /containers/abc123/restart?t=1",
            "POST /containers/abc123/restart?t=1"
        ]
    );
}

#[test]
fn restart_fails_without_a_new_run_within_the_budget() {
    let fake = Fake::new();
    fake.with("web-1", "abc123", "running");
    fake.state.lock().expect("state").stuck = true;
    let records = fake.records();
    let order = fake.order(&json!({"timeout_seconds": 2}));
    assert_eq!(
        container_restart(&order, "7-restart", &records).map_err(|failure| failure.code),
        Err("docker.restart_unverified")
    );
    assert_eq!(
        container_restart(&order, "7-restart", &records).map_err(|failure| failure.code),
        Err("docker.restart_unresolved")
    );
    assert_eq!(fake.changing().len(), 1);
    assert_eq!(
        container_restart(
            &fake.order(&json!({"name": "web-2"})),
            "9-restart",
            &records
        )
        .map_err(|failure| failure.code),
        Err("docker.container_missing")
    );
}

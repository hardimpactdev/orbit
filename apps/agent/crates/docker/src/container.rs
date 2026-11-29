//! `docker.container.ensure` and `docker.container.restart`: one existing Docker container, by its exact name.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::Failure;

/// The socket of a system Docker Engine, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;
/// How long a read-back waits between two reads.
const PAUSE: Duration = Duration::from_millis(250);

/// A container name as Docker admits it: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("a valid pattern"));
/// A `State.StartedAt` as Docker writes it: UTC, with an optional fraction of up to nine digits.
static STARTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?Z$").expect("a valid pattern")
});

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: State,
    #[serde(default)]
    stop_seconds: Option<u64>,
    #[serde(default)]
    force: bool,
    timeout_seconds: u64,
    /// The image the read-back requires as `Config.Image`; only with `parity`.
    #[serde(default)]
    image: Option<String>,
    /// Converges as the container branch of `process.ensure_state` did (feature `docker.container.parity`).
    #[serde(default)]
    parity: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    #[serde(default)]
    stop_seconds: Option<u64>,
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Stopped,
    Absent,
}

/// What the primitive reads of the container.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    id: String,
    status: String,
    started_at: String,
    /// `HostConfig.AutoRemove`: Docker deletes the container when it stops.
    auto_remove: bool,
    /// `Config.Image`, empty when Docker answers none.
    image: String,
}

/// Which execution of its order a restart is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Attempt<'record> {
    /// The order's first execution: no earlier one can have acted.
    Fresh,
    /// A repeat the journal handed back for crash recovery, with the record an earlier execution journaled, if any.
    Recovered(Option<&'record Value>),
}

/// The answer of `docker.container.restart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Restart {
    /// `now` for this execution's restart, `recovered` for a repeat that found the record of an earlier one.
    pub restarted: &'static str,
    /// The new run's `State.StartedAt`.
    pub started_at: String,
}

/// Converges one existing container to the order's state and answers the number of changes; a repeat answers 0.
///
/// It never creates a container. `absent` deletes exactly the container of that name, by its ID, and never a volume; a
/// running one only with `force`. A container that Docker removes when it stops is never started, stopped or deleted.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container
/// ordered `running` or `stopped`; `docker.container_auto_remove` for any change, removal included, of a container that
/// Docker deletes when it stops; `docker.container_running` for a running container to remove without `force`;
/// `docker.container_state_unsupported` for a container neither running nor exited; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the container
/// does not read back as ordered. With `parity`, the codes of [`ensure_parity`].
pub fn container_ensure(input: &Value) -> Result<u32, Failure> {
    let input: EnsureInput = serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if input.parity {
        return ensure_parity(&input);
    }
    if input.image.is_some() {
        return Err(invalid("image needs parity"));
    }
    check(input.socket.as_deref(), &input.name, input.timeout_seconds, input.stop_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let stop = input.stop_seconds.unwrap_or(10);
    let found = read(&docker, &input.name)?;

    if input.state == State::Absent {
        let Some(container) = found else { return Ok(0) };
        // Docker may already be removing it, and a delete would race that removal: whatever its status, with or without
        // `force`, the order refuses it like a start or a stop.
        refuse_auto_remove(&input.name, &container)?;
        if container.status != "exited" && container.status != "created" && !input.force {
            return Err(Failure::new("docker.container_running", format!("{} is {}", input.name, container.status)));
        }
        // `v=false`: the container's volumes stay, so one order never removes a second resource.
        let url = format!("/containers/{}?v=false&force={}", container.id, input.force);
        // A 404 means the container went meanwhile; only the final read decides absence.
        let changes = match docker.request("DELETE", &url)? {
            Answer { status: 204, .. } => 1,
            Answer { status: 404, .. } => 0,
            other => return Err(unexpected(&url, &other)),
        };
        return match read(&docker, &input.name)? {
            None => Ok(changes),
            Some(_) => Err(Failure::new("docker.readback_mismatch", format!("{} is still there", input.name))),
        };
    }

    let container = found.ok_or_else(|| Failure::new("docker.container_missing", format!("{} is missing", input.name)))?;
    let (want, url) = match (input.state, container.status.as_str()) {
        (State::Running, "running") | (State::Stopped, "exited") => return Ok(0),
        (State::Running, "exited" | "created") => ("running", format!("/containers/{}/start", container.id)),
        (State::Stopped, "running") => ("exited", format!("/containers/{}/stop?t={stop}", container.id)),
        (_, status) => {
            return Err(Failure::new("docker.container_state_unsupported", format!("{} is {status}", input.name)));
        }
    };
    refuse_auto_remove(&input.name, &container)?;
    // 304: Docker found the container already in that state, so this order changed nothing.
    let changes = match docker.request("POST", &url)? {
        Answer { status: 204, .. } => 1,
        Answer { status: 304, .. } => 0,
        other => return Err(unexpected(&url, &other)),
    };
    match read(&docker, &input.name)? {
        Some(after) if after.id == container.id && after.status == want => Ok(changes),
        other => Err(Failure::new("docker.readback_mismatch", format!("{} reads {other:?}, not {want}", input.name))),
    }
}

/// `parity`: the container branch of `process.ensure_state`, for its start and stop. One read, the start or stop only when
/// the status is not `running` or `exited` as ordered, whatever it is, and one read-back of the status and, with `image`,
/// of `Config.Image`. Each request has `timeout_seconds` of its own, as each `docker` command of that branch had
/// `timeout 20`, and the stop sends no `t`, so Docker waits the container's own stop timeout, as `docker container stop`.
///
/// # Errors
///
/// Each code names one phase: `docker.input_invalid` for the input, `docker.container_missing` for any failure of the
/// first read, `docker.api_failed` for any failure of the start or stop, `docker.readback_failed` for any failure of the
/// read-back, then `docker.readback_mismatch` for another status and `docker.image_mismatch` for another image. As the base,
/// it stops a container that Docker deletes when it stops, and its read-back then fails `docker.readback_failed`.
fn ensure_parity(input: &EnsureInput) -> Result<u32, Failure> {
    let want = match input.state {
        State::Running => "running",
        State::Stopped => "exited",
        State::Absent => return Err(invalid("parity converges to running or stopped")),
    };
    if input.stop_seconds.is_some() || input.force {
        return Err(invalid("parity takes no stop_seconds or force"));
    }
    if input.image.as_deref().is_some_and(|image| image.is_empty() || image.len() > 512 || image.chars().any(|c| c.is_whitespace() || c.is_control())) {
        return Err(invalid("image"));
    }
    check(input.socket.as_deref(), &input.name, input.timeout_seconds, None)?;
    let docker = || system(input.socket.as_deref(), input.timeout_seconds);
    let phase = |code: &'static str| move |failure: Failure| Failure::new(code, failure.detail);
    let container = read(&docker(), &input.name)
        .map_err(phase("docker.container_missing"))?
        .ok_or_else(|| Failure::new("docker.container_missing", format!("{} is missing", input.name)))?;
    let mut changes = 0;
    if container.status != want {
        let verb = if input.state == State::Running { "start" } else { "stop" };
        let url = format!("/containers/{}/{verb}", container.id);
        // `docker container start` and `stop` exit 0 on a 304 too, and the base counted every command that exited 0.
        match docker().request("POST", &url).map_err(phase(API_FAILED))? {
            Answer { status: 204 | 304, .. } => changes = 1,
            other => return Err(Failure::new(API_FAILED, unexpected(&url, &other).detail)),
        }
    }
    let after = read(&docker(), &input.name)
        .map_err(phase("docker.readback_failed"))?
        .ok_or_else(|| Failure::new("docker.readback_failed", format!("{} is missing", input.name)))?;
    if after.status != want {
        return Err(Failure::new("docker.readback_mismatch", format!("{}: State.Status={}, not {want}", input.name, after.status)));
    }
    if let Some(image) = input.image.as_deref().filter(|image| after.image != *image) {
        return Err(Failure::new("docker.image_mismatch", format!("{}: Config.Image={}, not {image}", input.name, after.image)));
    }
    Ok(changes)
}

/// Restarts one container at most once per order and answers its new run.
///
/// `recorded` is the record an earlier execution of this order journaled, and `record` journals this execution's record
/// before it calls Docker: the container's ID and `State.StartedAt`. Only a missing record of a fresh order allows the
/// restart: a `recovered` order without one may have acted before its record was lost, so it refuses. A repeat
/// that finds the record never restarts again: it waits within the budget for a run of that container that started after
/// the recorded one. A record without both fields refuses, and neither restarts nor proves a restart.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container;
/// `docker.container_auto_remove` for a container that Docker deletes when it stops; `docker.record_invalid` for an
/// incomplete record; `docker.record_failed` when the record cannot be journaled; `docker.api_failed` for a request Docker
/// refuses or answers unexpectedly; `docker.restart_unverified` when no newer run shows within the budget,
/// `docker.restart_unresolved` when none shows after an earlier attempt, or a recovered order has no record.
pub fn container_restart(input: &Value, attempt: Attempt<'_>, record: &dyn Fn(&Value) -> Result<(), String>) -> Result<Restart, Failure> {
    let input: RestartInput = serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(input.socket.as_deref(), &input.name, input.timeout_seconds, input.stop_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let (id, before, restarted, unverified) = if let Attempt::Recovered(Some(recorded)) = attempt {
        let field = |key: &str| recorded.get(key).and_then(Value::as_str).filter(|value| !value.is_empty());
        let (Some(id), Some(before)) = (field("id"), field("started_at").and_then(started)) else {
            return Err(Failure::new("docker.record_invalid", format!("{}: the record {recorded}", input.name)));
        };
        (id.to_owned(), before, "recovered", "docker.restart_unresolved")
    } else if attempt != Attempt::Fresh {
        return Err(Failure::new("docker.restart_unresolved", format!("{}: a recovered order without a record", input.name)));
    } else {
        let container = read(&docker, &input.name)?
            .ok_or_else(|| Failure::new("docker.container_missing", format!("{} is missing", input.name)))?;
        refuse_auto_remove(&input.name, &container)?;
        let before = started(&container.started_at)
            .ok_or_else(|| Failure::new(API_FAILED, format!("{}: StartedAt {}", input.name, container.started_at)))?;
        record(&json!({"id": container.id, "started_at": container.started_at}))
            .map_err(|detail| Failure::new("docker.record_failed", detail))?;
        let url = format!("/containers/{}/restart?t={}", container.id, input.stop_seconds.unwrap_or(10));
        match docker.request("POST", &url)? {
            Answer { status: 204, .. } => {}
            other => return Err(unexpected(&url, &other)),
        }
        (container.id, before, "now", "docker.restart_unverified")
    };
    loop {
        let after = read(&docker, &input.name)?;
        if let Some(after) = &after {
            if after.id == id && after.status == "running" && started(&after.started_at).is_some_and(|run| run > before) {
                return Ok(Restart { restarted, started_at: after.started_at.clone() });
            }
        }
        if docker.remaining().is_none_or(|left| left <= PAUSE) {
            return Err(Failure::new(unverified, format!("{}: no run of {id} newer than the record: {after:?}", input.name)));
        }
        std::thread::sleep(PAUSE);
    }
}

/// A `State.StartedAt` as a value that orders runs: its seconds, then its fraction in nanoseconds.
fn started(text: &str) -> Option<(String, u32)> {
    let parts = STARTED.captures(text)?;
    let fraction = parts.get(2).map_or("", |fraction| fraction.as_str());
    let nanos = format!("{fraction:0<9}").parse().ok()?;
    Some((parts[1].to_owned(), nanos))
}

/// Docker deletes a container with `HostConfig.AutoRemove` once it stops, so a start, a stop or a restart of it would be a
/// deletion.
fn refuse_auto_remove(name: &str, container: &Found) -> Result<(), Failure> {
    if container.auto_remove {
        return Err(Failure::new("docker.container_auto_remove", format!("{name} is removed when it stops")));
    }
    Ok(())
}

fn invalid(detail: &str) -> Failure {
    Failure::new("docker.input_invalid", detail)
}

fn check(socket: Option<&str>, name: &str, timeout: u64, stop: Option<u64>) -> Result<(), Failure> {
    if let Some(socket) = socket {
        if !socket.starts_with('/') || socket.split('/').any(|part| part == "..") {
            return Err(invalid("socket"));
        }
    }
    if !NAME.is_match(name) {
        return Err(invalid("name"));
    }
    if timeout == 0 || timeout > MAX_SECONDS {
        return Err(invalid("timeout_seconds"));
    }
    if stop.unwrap_or(10) >= timeout {
        return Err(invalid("stop_seconds must be under timeout_seconds"));
    }
    Ok(())
}

fn system(socket: Option<&str>, timeout: u64) -> NodeSystem {
    NodeSystem::new(socket.unwrap_or(DEFAULT_SOCKET), Instant::now() + Duration::from_secs(timeout))
}

/// The container of exactly that name, or `None` when Docker holds none. Docker also resolves an ID prefix, so an answer
/// for another name is refused. An answer without its auto-remove policy is refused too.
fn read(docker: &NodeSystem, name: &str) -> Result<Option<Found>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let text = |pointer: &str| answer.body.pointer(pointer).and_then(Value::as_str).map(str::to_owned);
    if text("/Name").as_deref() != Some(format!("/{name}").as_str()) {
        return Err(Failure::new(API_FAILED, format!("{url}: an answer for {:?}", text("/Name"))));
    }
    let auto_remove = answer.body.pointer("/HostConfig/AutoRemove").and_then(Value::as_bool);
    match (text("/Id"), text("/State/Status"), text("/State/StartedAt"), auto_remove) {
        (Some(id), Some(status), Some(started_at), Some(auto_remove)) if !id.is_empty() => {
            Ok(Some(Found { id, status, started_at, auto_remove, image: text("/Config/Image").unwrap_or_default() }))
        }
        _ => Err(Failure::new(API_FAILED, format!("{url}: no Id, State or HostConfig.AutoRemove"))),
    }
}

fn unexpected(url: &str, answer: &Answer) -> Failure {
    let code = if answer.status == 408 { TIMEOUT } else { API_FAILED };
    Failure::new(code, format!("{url}: HTTP {} {}", answer.status, answer.body))
}

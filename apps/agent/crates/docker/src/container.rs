//! `docker.container.ensure` and `docker.container.restart`: one existing Docker container, by its exact name.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::Failure;

/// The socket of a system Docker Engine, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;
/// How long a read-back waits between two reads.
const PAUSE: Duration = Duration::from_millis(250);
/// How old a restart record must be before a prune removes it: past the journal's 24-hour `done` retention.
const RECORD_RETENTION: Duration = Duration::from_secs(2 * 24 * 60 * 60);

/// A container name as Docker admits it: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("a valid pattern"));
/// An order's key, `<operation>-<step>`: the only characters a record's file name holds.
static KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9-]{0,127}$").expect("a valid pattern"));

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
    #[serde(default)]
    remove_volumes: bool,
    timeout_seconds: u64,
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
}

/// The answer of `docker.container.restart`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Restart {
    /// `now` for this execution's restart, `recovered` for a replay that found the record of an earlier one.
    pub restarted: &'static str,
    /// The new run's `State.StartedAt`.
    pub started_at: String,
}

/// Converges one existing container to the order's state and answers the number of changes; a repeat answers 0.
///
/// It never creates a container. `absent` deletes exactly the container of that name, by its ID; a running one only with
/// `force`, and its anonymous volumes only with `remove_volumes`.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container
/// ordered `running` or `stopped`; `docker.container_running` for a running container to remove without `force`;
/// `docker.container_state_unsupported` for a container neither running nor exited; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the container
/// does not read back as ordered.
pub fn container_ensure(input: &Value) -> Result<u32, Failure> {
    let input: EnsureInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    if input.remove_volumes && input.state != State::Absent {
        return Err(invalid("remove_volumes without absent"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let stop = input.stop_seconds.unwrap_or(10);
    let found = read(&docker, &input.name)?;

    if input.state == State::Absent {
        let Some(container) = found else { return Ok(0) };
        if container.status != "exited" && container.status != "created" && !input.force {
            return Err(Failure::new(
                "docker.container_running",
                format!("{} is {}", input.name, container.status),
            ));
        }
        let url = format!(
            "/containers/{}?v={}&force={}",
            container.id, input.remove_volumes, input.force
        );
        // A 404 means the container went meanwhile; only the final read decides absence.
        let changes = match docker.request("DELETE", &url)? {
            Answer { status: 204, .. } => 1,
            Answer { status: 404, .. } => 0,
            other => return Err(unexpected(&url, &other)),
        };
        return match read(&docker, &input.name)? {
            None => Ok(changes),
            Some(_) => Err(Failure::new(
                "docker.readback_mismatch",
                format!("{} is still there", input.name),
            )),
        };
    }

    let container = found.ok_or_else(|| {
        Failure::new(
            "docker.container_missing",
            format!("{} is missing", input.name),
        )
    })?;
    let (want, url) = match (input.state, container.status.as_str()) {
        (State::Running, "running") | (State::Stopped, "exited") => return Ok(0),
        (State::Running, "exited" | "created") => {
            ("running", format!("/containers/{}/start", container.id))
        }
        (State::Stopped, "running") => (
            "exited",
            format!("/containers/{}/stop?t={stop}", container.id),
        ),
        (_, status) => {
            return Err(Failure::new(
                "docker.container_state_unsupported",
                format!("{} is {status}", input.name),
            ));
        }
    };
    match docker.request("POST", &url)? {
        Answer {
            status: 204 | 304, ..
        } => {}
        other => return Err(unexpected(&url, &other)),
    }
    match read(&docker, &input.name)? {
        Some(after) if after.id == container.id && after.status == want => Ok(1),
        other => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} reads {other:?}, not {want}", input.name),
        )),
    }
}

/// Restarts one container at most once per order and answers its new run.
///
/// Before it calls Docker, it records the container's ID and run (`State.StartedAt`) under the order's `key` in `records`,
/// durably. A replay that finds that record never restarts again: it waits within the budget for a run other than the
/// recorded one. Either way it reads back the same container `running` with a new `StartedAt` before the deadline.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape or a key that is not `<operation>-<step>`;
/// `docker.container_missing` for a missing container; `docker.record_failed` when the record cannot be written;
/// `docker.api_failed` for a request Docker refuses or answers unexpectedly; `docker.restart_unverified` when no new run
/// shows within the budget, `docker.restart_unresolved` when none shows after an earlier attempt.
pub fn container_restart(input: &Value, key: &str, records: &Attempts) -> Result<Restart, Failure> {
    let input: RestartInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    if !KEY.is_match(key) {
        return Err(invalid("key"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let (before, restarted, unverified) = if let Some(before) = records.recorded(key) {
        (before, "recovered", "docker.restart_unresolved")
    } else {
        let container = read(&docker, &input.name)?.ok_or_else(|| {
            Failure::new(
                "docker.container_missing",
                format!("{} is missing", input.name),
            )
        })?;
        let before = format!("{}\n{}", container.id, container.started_at);
        records
            .record(key, &before)
            .map_err(|detail| Failure::new("docker.record_failed", detail))?;
        let url = format!(
            "/containers/{}/restart?t={}",
            container.id,
            input.stop_seconds.unwrap_or(10)
        );
        match docker.request("POST", &url)? {
            Answer { status: 204, .. } => {}
            other => return Err(unexpected(&url, &other)),
        }
        (before, "now", "docker.restart_unverified")
    };
    let (id, started) = before.split_once('\n').unwrap_or((before.as_str(), ""));
    loop {
        let after = read(&docker, &input.name)?;
        if let Some(after) = &after {
            if after.id == id && after.status == "running" && after.started_at != started {
                return Ok(Restart {
                    restarted,
                    started_at: after.started_at.clone(),
                });
            }
        }
        if docker.remaining().is_none_or(|left| left <= PAUSE) {
            return Err(Failure::new(
                unverified,
                format!(
                    "{}: no new run of {id} within the budget: {after:?}",
                    input.name
                ),
            ));
        }
        std::thread::sleep(PAUSE);
    }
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
    NodeSystem::new(
        socket.unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(timeout),
    )
}

/// The container of exactly that name, or `None` when Docker holds none. Docker also resolves an ID prefix, so an answer
/// for another name is refused.
fn read(docker: &NodeSystem, name: &str) -> Result<Option<Found>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let text = |pointer: &str| {
        answer
            .body
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    if text("/Name").as_deref() != Some(format!("/{name}").as_str()) {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: an answer for {:?}", text("/Name")),
        ));
    }
    match (text("/Id"), text("/State/Status"), text("/State/StartedAt")) {
        (Some(id), Some(status), Some(started_at)) if !id.is_empty() => Ok(Some(Found {
            id,
            status,
            started_at,
        })),
        _ => Err(Failure::new(API_FAILED, format!("{url}: no Id or State"))),
    }
}

fn unexpected(url: &str, answer: &Answer) -> Failure {
    let code = if answer.status == 408 {
        TIMEOUT
    } else {
        API_FAILED
    };
    Failure::new(
        code,
        format!("{url}: HTTP {} {}", answer.status, answer.body),
    )
}

/// The restart records of one folder that the executor names: one synced file per order (`<operation>-<step>`), holding
/// the container's ID and run before the restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempts {
    dir: PathBuf,
}

impl Attempts {
    /// The records in `dir`.
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Durably records the order's attempt with `content`.
    ///
    /// # Errors
    ///
    /// Why the record could not be written and synced.
    pub fn record(&self, key: &str, content: &str) -> Result<(), String> {
        use std::io::Write as _;
        std::fs::create_dir_all(&self.dir).map_err(|error| error.to_string())?;
        let mut file =
            std::fs::File::create(self.dir.join(key)).map_err(|error| error.to_string())?;
        file.write_all(content.as_bytes())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        std::fs::File::open(&self.dir)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| error.to_string())
    }

    /// The content the order recorded, if it recorded an attempt.
    pub fn recorded(&self, key: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(key)).ok()
    }

    /// Removes the records older than two days. Call it only once the journal has recovered every open order, as for the
    /// process family's restart attempts.
    pub fn prune_recovered(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > RECORD_RETENTION);
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

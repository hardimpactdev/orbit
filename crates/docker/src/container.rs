//! `docker.container.ensure`, `docker.container.restart` and `docker.container.read`: one existing Docker container, by its
//! exact name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{encode, Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::Failure;

/// The socket of a system Docker Engine, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/run/docker.sock";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;
/// The most label names one `labels` order may name.
const MOST_LABELS: usize = 32;
/// The most bytes in one label name.
const LABEL_NAME_BYTES: usize = 256;

/// The pause between two reads of a restart's read-back.
const PAUSE: Duration = Duration::from_millis(250);
/// The most containers one label list answers.
const MOST_LISTED: usize = 64;

/// `State.StartedAt` as Docker writes it, in UTC: whole seconds, then up to nine digits of a fraction.
static STARTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(?:\.(\d{1,9}))?Z$")
        .expect("a valid pattern")
});

/// A container name as Docker admits it: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$").expect("a valid pattern"));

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
}

/// A `parity` order (feature `docker.container.parity`): it has no field for a removal, a stop wait or `force`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ParityInput {
    parity: bool,
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Converge,
    /// The image the read-back requires as `Config.Image`.
    #[serde(default)]
    image: Option<String>,
    /// Each request's own limit.
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Converge {
    Running,
    Stopped,
}

/// The fields a parity read takes from a container's inspect; it skips every other field, however large.
#[derive(Debug, Deserialize)]
struct Inspected {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "State")]
    state: InspectedState,
    #[serde(rename = "Config", default)]
    config: InspectedConfig,
}

#[derive(Debug, Deserialize)]
struct InspectedState {
    #[serde(rename = "Status")]
    status: String,
}

#[derive(Debug, Default, Deserialize)]
struct InspectedConfig {
    #[serde(rename = "Image", default)]
    image: String,
}

/// The fields a read of a run takes from a container's inspect, each as `docker container inspect` decodes it: a missing or
/// `null` string is empty, and a value of another type fails the read.
#[derive(Debug, Deserialize)]
struct InspectedRun {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<RunState>,
    #[serde(rename = "Config", default)]
    config: Option<RunConfig>,
}

#[derive(Debug, Deserialize)]
struct RunState {
    #[serde(rename = "Status", default)]
    status: Option<String>,
    #[serde(rename = "StartedAt", default)]
    started_at: Option<String>,
    #[serde(rename = "Health", default)]
    health: Option<RunHealth>,
}

/// `State.Health`, present when the image or the container defines a `HEALTHCHECK`.
#[derive(Debug, Deserialize)]
struct RunHealth {
    #[serde(rename = "Status", default)]
    status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunConfig {
    #[serde(rename = "Image", default)]
    image: Option<String>,
}

/// A read that also keeps the named labels and the network names. Every other inspect field is ignored, so it is never
/// copied into the answer or a failure.
#[derive(Debug, Deserialize)]
struct MembershipRun {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<RunState>,
    #[serde(rename = "Config", default)]
    config: Option<MembershipConfig>,
    #[serde(rename = "NetworkSettings", default)]
    network_settings: Option<NetworkSettings>,
}

#[derive(Debug, Deserialize)]
struct MembershipConfig {
    #[serde(rename = "Image", default)]
    image: Option<String>,
    #[serde(rename = "Labels", default)]
    labels: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct NetworkSettings {
    #[serde(rename = "Networks", default)]
    networks: Option<Value>,
}

/// The parts of a run [`assemble`] checks. `config` is whether `Config` was present. `image` is `Config.Image`.
struct RunFields {
    id: Option<String>,
    name: Option<String>,
    state: Option<RunState>,
    config: bool,
    image: Option<String>,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListInput {
    #[serde(default)]
    socket: Option<String>,
    /// Every label a listed container carries, with its value.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    timeout_seconds: u64,
}

/// The input without its `replay`, which only the named field `"replay": "first"` sets: the executor's journal reads it from
/// the order (`Action::replay`), and the read itself is the same. Any other value is refused. A positional input keeps the
/// read's own slots and no more, so an added slot, `"first"` included, is refused as any extra element is.
fn without_replay(input: &Value) -> Result<Value, Failure> {
    let mut input = input.clone();
    match input
        .as_object_mut()
        .and_then(|fields| fields.remove("replay"))
    {
        Some(Value::String(replay)) if replay == "first" => Ok(input),
        Some(_) => Err(invalid("replay")),
        None => Ok(input),
    }
}

/// Removes `labels` from an object order. `None` when the field is absent, including a positional order, which has no slot
/// for it. The list is 0 to [`MOST_LABELS`] names, each 1 to [`LABEL_NAME_BYTES`] bytes, with no whitespace, control
/// character or duplicate.
fn take_labels(input: &mut Value) -> Result<Option<Vec<String>>, Failure> {
    let Some(raw) = input
        .as_object_mut()
        .and_then(|fields| fields.remove("labels"))
    else {
        return Ok(None);
    };
    let Value::Array(names) = raw else {
        return Err(invalid("labels"));
    };
    if names.len() > MOST_LABELS {
        return Err(invalid("labels"));
    }
    let mut seen = BTreeSet::new();
    let mut labels = Vec::with_capacity(names.len());
    for name in names {
        let Value::String(name) = name else {
            return Err(invalid("labels"));
        };
        if !label_name(&name) || !seen.insert(name.clone()) {
            return Err(invalid("labels"));
        }
        labels.push(name);
    }
    Ok(Some(labels))
}

/// One label name: non-empty, bounded, and free of whitespace and control characters.
fn label_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= LABEL_NAME_BYTES
        && name.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

/// The answer of `docker.container.read`: one container's run, status and image. `labels` and `networks` are set only when
/// the order names `labels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Container {
    /// `Id`.
    pub id: String,
    /// `State.StartedAt`.
    pub started_at: String,
    /// `State.Status`.
    pub status: String,
    /// `Config.Image`.
    pub image: String,
    /// `State.Health.Status` when the container has a Docker `HEALTHCHECK`: `starting`, `healthy` or `unhealthy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// The named labels the container has. A name it does not have is left out. Absent when the order names no `labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<BTreeMap<String, String>>,
    /// The networks the container is attached to, sorted by name. Absent when the order names no `labels`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<String>>,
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
}

/// Converges one container to the order's state and answers the number of changes; a repeat answers 0.
///
/// Without `create` it never creates a container. `absent` deletes exactly the container of that name, by its ID, and
/// never a volume; a running one only with `force`. A container that Docker removes when it stops is never started,
/// stopped or deleted. With `create` (feature `docker.container.create`) a missing container is created from the named
/// image. See [`crate::create::ensure`].
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container
/// ordered `running` or `stopped`; `docker.container_auto_remove` for any change, removal included, of a container that
/// Docker deletes when it stops; `docker.container_running` for a running container to remove without `force`;
/// `docker.container_state_unsupported` for a container neither running nor exited; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the container
/// does not read back as ordered. An order with a `parity` field, whatever its value, is a parity order: see
/// [`ensure_parity`].
pub fn container_ensure(input: &Value) -> Result<u32, Failure> {
    if input.get("parity").is_some() {
        return ensure_parity(input);
    }
    if input.get("create").is_some() {
        return crate::create::ensure(input);
    }
    let input: EnsureInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let stop = input.stop_seconds.unwrap_or(10);
    let found = read(&docker, &input.name)?;

    if input.state == State::Absent {
        let Some(container) = found else { return Ok(0) };
        // Docker may already be removing it, and a delete would race that removal: whatever its status, with or without
        // `force`, the order refuses it like a start or a stop.
        refuse_auto_remove(
            &input.name,
            if container.auto_remove {
                WhenStopped::Removed
            } else {
                WhenStopped::Kept
            },
        )?;
        if container.status != "exited" && container.status != "created" && !input.force {
            return Err(Failure::new(
                "docker.container_running",
                format!("{} is {}", input.name, container.status),
            ));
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
    refuse_auto_remove(
        &input.name,
        if container.auto_remove {
            WhenStopped::Removed
        } else {
            WhenStopped::Kept
        },
    )?;
    // 304: Docker found the container already in that state, so this order changed nothing.
    let changes = match docker.request("POST", &url)? {
        Answer { status: 204, .. } => 1,
        Answer { status: 304, .. } => 0,
        other => return Err(unexpected(&url, &other)),
    };
    match read(&docker, &input.name)? {
        Some(after) if after.id == container.id && after.status == want => Ok(changes),
        other => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} reads {other:?}, not {want}", input.name),
        )),
    }
}

/// `parity`: the container branch of `process.ensure_state`, for its start and stop. One read, the start or stop only when
/// the status is not `running` or `exited` as ordered, whatever it is, and one read-back of the status and, with `image`,
/// of `Config.Image`. Each request has `timeout_seconds` of its own, as each `docker` command of that branch had
/// `timeout 20`, and the stop sends no `t`, so Docker waits the container's own stop timeout, as `docker container stop`.
///
/// # Errors
///
/// Each code names one phase: `docker.input_invalid` for the input, which needs `parity: true`, refuses a field the parity
/// input lacks (`stop_seconds`, `force`) by its presence, whatever its value, and refuses an explicit `null` for any field; `docker.container_missing` for any failure of the
/// first read, `docker.api_failed` for any failure of the start or stop, `docker.readback_failed` for any failure of the
/// read-back, then `docker.readback_mismatch` for another status and `docker.image_mismatch` for another image. As the base,
/// it stops a container that Docker deletes when it stops, and its read-back then fails `docker.readback_failed`.
fn ensure_parity(input: &Value) -> Result<u32, Failure> {
    // A `null` is a present field, not an omitted one.
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let input: ParityInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !input.parity {
        return Err(invalid("parity must be true"));
    }
    let want = match input.state {
        Converge::Running => "running",
        Converge::Stopped => "exited",
    };
    if input
        .image
        .as_deref()
        .is_some_and(|image| !image_valid(image))
    {
        return Err(invalid("image"));
    }
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    // A new deadline for each request.
    let docker = || system(input.socket.as_deref(), input.timeout_seconds);
    let phase = |code: &'static str| move |failure: Failure| Failure::new(code, failure.detail);
    let container = inspect(&docker(), &input.name)
        .map_err(phase("docker.container_missing"))?
        .ok_or_else(|| {
            Failure::new(
                "docker.container_missing",
                format!("{} is missing", input.name),
            )
        })?;
    let mut changes = 0;
    if container.state.status != want {
        let verb = if input.state == Converge::Running {
            "start"
        } else {
            "stop"
        };
        let url = format!("/containers/{}/{verb}", container.id);
        // `docker container start` and `stop` exit 0 on a 304 too, and the base counted every command that exited 0.
        match docker().request("POST", &url).map_err(phase(API_FAILED))? {
            Answer {
                status: 204 | 304, ..
            } => changes = 1,
            other => return Err(Failure::new(API_FAILED, unexpected(&url, &other).detail)),
        }
    }
    let after = inspect(&docker(), &input.name)
        .map_err(phase("docker.readback_failed"))?
        .ok_or_else(|| {
            Failure::new(
                "docker.readback_failed",
                format!("{} is missing", input.name),
            )
        })?;
    if after.state.status != want {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!(
                "{}: State.Status={}, not {want}",
                input.name, after.state.status
            ),
        ));
    }
    if let Some(image) = input
        .image
        .as_deref()
        .filter(|image| after.config.image != *image)
    {
        return Err(Failure::new(
            "docker.image_mismatch",
            format!(
                "{}: Config.Image={}, not {image}",
                input.name, after.config.image
            ),
        ));
    }
    Ok(changes)
}

/// Reads one container's run, status and image by its exact name, and changes nothing. With `labels`, it also answers
/// those labels and the networks the container is attached to.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape, which refuses an explicit `null` for any field;
/// `docker.container_missing` for any failure of the read: a missing container, an answer for another name, a refused or
/// late request, or a run that `docker container inspect` would not give as five fields (see [`run_of`]). With `labels`,
/// the same code covers a `Labels` or `Networks` value of the wrong shape. The detail names the field, not its value.
/// `docker.output_too_large` when that membership answer does not fit one reply. Its detail is the encoded size, not a
/// copied value.
pub fn container_read(input: &Value) -> Result<Container, Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let mut input = without_replay(input)?;
    let labels = take_labels(&mut input)?;
    let input: ReadInput =
        serde_json::from_value(input).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    match labels {
        None => run_of(
            input.socket.as_deref(),
            &input.name,
            input.timeout_seconds,
            "docker.container_missing",
        ),
        Some(labels) => read_membership(
            input.socket.as_deref(),
            &input.name,
            input.timeout_seconds,
            &labels,
        ),
    }
}

/// One read of a container's run by its exact name, within its own `timeout` seconds, as the process family's
/// `docker container inspect --format '{{.Name}} {{.Id}} {{.State.StartedAt}} {{.State.Status}} {{.Config.Image}}'`, which
/// needed exactly five whitespace-separated fields. Any failure is `code`: a failed request, an answer the Docker client
/// would not read, a missing container, another `Name`, no `State` or `Config`, or an `Id`, `StartedAt`, `Status` or
/// `Image` that is empty or holds whitespace.
fn run_of(
    socket: Option<&str>,
    name: &str,
    timeout: u64,
    code: &'static str,
) -> Result<Container, Failure> {
    let url = format!("/containers/{name}/json");
    let fail = |detail: String| Failure::new(code, detail);
    // As the Docker client of `docker container inspect`: a 2xx or 3xx answer, a redirect included, carries the inspect.
    // A 204 or a 304 has no body, so it fails as the client's decode of an empty body does.
    let found = match system(socket, timeout).read_fields_when::<InspectedRun>(&url, |status| {
        (200..400).contains(&status) && status != 204 && status != 304
    }) {
        Ok((_, Some(found))) => found,
        Ok((status, None)) => return Err(fail(format!("{url}: HTTP {status}"))),
        Err(failure) => return Err(fail(failure.detail)),
    };
    let (config, image) = match found.config {
        Some(config) => (true, config.image),
        None => (false, None),
    };
    assemble(
        &url,
        name,
        RunFields {
            id: found.id,
            name: found.name,
            state: found.state,
            config,
            image,
        },
        code,
    )
}

/// The same read as [`run_of`], also keeping the named labels and the network names. A value that is not copied is not
/// formatted into the failure. An answer that does not fit one reply fails `docker.output_too_large`.
fn read_membership(
    socket: Option<&str>,
    name: &str,
    timeout: u64,
    wanted: &[String],
) -> Result<Container, Failure> {
    let url = format!("/containers/{name}/json");
    let fail = |detail: String| Failure::new("docker.container_missing", detail);
    let found = match system(socket, timeout).read_fields_when::<MembershipRun>(&url, |status| {
        (200..400).contains(&status) && status != 204 && status != 304
    }) {
        Ok((_, Some(found))) => found,
        Ok((status, None)) => return Err(fail(format!("{url}: HTTP {status}"))),
        Err(failure) => return Err(fail(failure.detail)),
    };
    let labels = found
        .config
        .as_ref()
        .and_then(|config| config.labels.clone());
    let networks = found
        .network_settings
        .and_then(|settings| settings.networks);
    let (config, image) = match found.config {
        Some(config) => (true, config.image),
        None => (false, None),
    };
    let mut container = assemble(
        &url,
        name,
        RunFields {
            id: found.id,
            name: found.name,
            state: found.state,
            config,
            image,
        },
        "docker.container_missing",
    )?;
    container.labels = Some(named_labels(labels, wanted, &url)?);
    container.networks = Some(network_names(networks, &url)?);
    // A label value or a network name has no input limit. The relay copies at most one reply, and a cut reply is not
    // JSON, so an answer that does not fit fails and nothing of it is returned.
    within_reply(&container, &url)?;
    Ok(container)
}

/// Refuses an answer whose JSON, encoded again as the reply's string, does not fit one relay reply
/// ([`crate::output_fits`]).
///
/// # Errors
///
/// `docker.output_too_large` when the answer does not fit. The detail is that encoded size, never a label value or a
/// network name.
fn within_reply(container: &Container, url: &str) -> Result<(), Failure> {
    // `json` in the executor sorts the object, which is the stdout the reply carries.
    let stdout = serde_json::to_value(container)
        .map_err(|_| {
            Failure::new(
                "docker.output_too_large",
                format!("{url}: the answer is not JSON"),
            )
        })?
        .to_string();
    if crate::output_fits(&stdout) {
        Ok(())
    } else {
        let bytes = serde_json::to_string(&stdout).map_or(stdout.len(), |encoded| encoded.len());
        Err(Failure::new(
            "docker.output_too_large",
            format!("{url}: {bytes} bytes"),
        ))
    }
}

/// The run [`run_of`] answers. A missing `Config` fails before `Config.Image` is read.
fn assemble(
    url: &str,
    name: &str,
    fields: RunFields,
    code: &'static str,
) -> Result<Container, Failure> {
    let fail = |detail: String| Failure::new(code, detail);
    let RunFields {
        id,
        name: found_name,
        state,
        config,
        image,
    } = fields;
    let Some(state) = state.filter(|_| config) else {
        return Err(fail(format!("{url}: no State or Config")));
    };
    if found_name.as_deref() != Some(format!("/{name}").as_str()) {
        return Err(fail(format!("{url}: an answer for {found_name:?}")));
    }
    let field = |value: Option<String>, key: &str| match value {
        Some(value) if !value.is_empty() && !value.chars().any(char::is_whitespace) => Ok(value),
        other => Err(fail(format!("{url}: {key} {other:?}"))),
    };
    let health = match state.health.and_then(|health| health.status) {
        None => None,
        Some(status) if status.is_empty() || status == "none" => None,
        status => Some(field(status, "State.Health.Status")?),
    };
    Ok(Container {
        id: field(id, "Id")?,
        started_at: field(state.started_at, "State.StartedAt")?,
        status: field(state.status, "State.Status")?,
        image: field(image, "Config.Image")?,
        health,
        labels: None,
        networks: None,
    })
}

/// The labels `wanted` names, and no others. A missing or `null` label is left out. The detail does not include a value.
fn named_labels(
    labels: Option<Value>,
    wanted: &[String],
    url: &str,
) -> Result<BTreeMap<String, String>, Failure> {
    let fail = |detail: String| Failure::new("docker.container_missing", detail);
    let map = match labels {
        None | Some(Value::Null) => return Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map,
        Some(_) => return Err(fail(format!("{url}: Config.Labels is not an object"))),
    };
    let mut kept = BTreeMap::new();
    for name in wanted {
        match map.get(name) {
            None | Some(Value::Null) => {}
            Some(Value::String(value)) => {
                kept.insert(name.clone(), value.clone());
            }
            Some(_) => return Err(fail(format!("{url}: label {name} is not a string"))),
        }
    }
    Ok(kept)
}

/// The names of the networks the container is attached to, sorted by name. Endpoint fields are dropped, not formatted.
fn network_names(networks: Option<Value>, url: &str) -> Result<Vec<String>, Failure> {
    let fail = |detail: String| Failure::new("docker.container_missing", detail);
    match networks {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) => {
            let mut names: Vec<String> = map.into_iter().map(|(name, _value)| name).collect();
            names.sort();
            Ok(names)
        }
        Some(_) => Err(fail(format!(
            "{url}: NetworkSettings.Networks is not an object"
        ))),
    }
}

/// An image reference as an order may name it: no whitespace or control character, at most 512 bytes.
fn image_valid(image: &str) -> bool {
    !image.is_empty()
        && image.len() <= 512
        && !image.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `name` is one Docker name: no wildcard and nothing to escape in a URL.
pub(crate) fn name_ok(name: &str) -> bool {
    NAME.is_match(name)
}

/// What Docker does with a container when it stops.
#[derive(Clone, Copy)]
pub(crate) enum WhenStopped {
    /// `HostConfig.AutoRemove`: a stop deletes the container.
    Removed,
    /// The container stays after it stops.
    Kept,
}

/// Docker deletes a container with `HostConfig.AutoRemove` once it stops, so a start, a stop or a restart of it would be a
/// deletion.
pub(crate) fn refuse_auto_remove(name: &str, when_stopped: WhenStopped) -> Result<(), Failure> {
    match when_stopped {
        WhenStopped::Removed => Err(Failure::new(
            "docker.container_auto_remove",
            format!("{name} is removed when it stops"),
        )),
        WhenStopped::Kept => Ok(()),
    }
}

/// An input the order does not admit.
pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("docker.input_invalid", detail)
}

fn check(socket: Option<&str>, name: &str, timeout: u64, stop: Option<u64>) -> Result<(), Failure> {
    target(socket, name, timeout)?;
    if stop.unwrap_or(10) >= timeout {
        return Err(invalid("stop_seconds must be under timeout_seconds"));
    }
    Ok(())
}

/// The socket, the resource name and the budget of an order.
pub(crate) fn target(socket: Option<&str>, name: &str, timeout: u64) -> Result<(), Failure> {
    if let Some(socket) = socket {
        if !socket.starts_with('/') || socket.split('/').any(|part| part == "..") {
            return Err(invalid("socket"));
        }
    }
    if !name_ok(name) {
        return Err(invalid("name"));
    }
    if timeout == 0 || timeout > MAX_SECONDS {
        return Err(invalid("timeout_seconds"));
    }
    Ok(())
}

/// The Docker Engine for one order, on its one deadline.
pub(crate) fn system(socket: Option<&str>, timeout: u64) -> NodeSystem {
    NodeSystem::new(
        socket.unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(timeout),
    )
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
    let auto_remove = answer
        .body
        .pointer("/HostConfig/AutoRemove")
        .and_then(Value::as_bool);
    match (
        text("/Id"),
        text("/State/Status"),
        text("/State/StartedAt"),
        auto_remove,
    ) {
        (Some(id), Some(status), Some(started_at), Some(auto_remove)) if !id.is_empty() => {
            Ok(Some(Found {
                id,
                status,
                started_at,
                auto_remove,
            }))
        }
        _ => Err(Failure::new(
            API_FAILED,
            format!("{url}: no Id, State or HostConfig.AutoRemove"),
        )),
    }
}

/// A parity read: the container of exactly that name, or `None` for a 404. It reads only the fields of [`Inspected`], so an
/// inspect of any size is read, as `docker container inspect` reads it. An answer for another name is refused.
fn inspect(docker: &NodeSystem, name: &str) -> Result<Option<Inspected>, Failure> {
    let url = format!("/containers/{name}/json");
    let found = match docker.read_fields::<Inspected>(&url)? {
        (200, Some(found)) => found,
        (404, _) => return Ok(None),
        (status, _) => return Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}"))),
    };
    if found.name != format!("/{name}") || found.id.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            format!(
                "{url}: an answer for {:?} with Id {:?}",
                found.name, found.id
            ),
        ));
    }
    Ok(Some(found))
}

/// A Docker answer this primitive does not accept.
pub(crate) fn unexpected(url: &str, answer: &Answer) -> Failure {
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

/// Restarts one container and answers the `State.StartedAt` of its new run.
///
/// One read by the exact name, one `POST /containers/<id>/restart?t=<stop_seconds>` (10 by default), then reads until the
/// same container runs with a later start. A container that Docker deletes when it stops is never restarted.
///
/// Ported from the old Orbit agent's `container_restart` (`apps/agent/crates/docker`), without its journal record: a
/// repeated order restarts again, as `systemctl restart` does.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` for a missing container;
/// `docker.container_auto_remove` for a container that Docker deletes when it stops; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.restart_unverified` when no newer run shows within the budget.
pub fn container_restart(input: &Value) -> Result<String, Failure> {
    let input: RestartInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    check(
        input.socket.as_deref(),
        &input.name,
        input.timeout_seconds,
        input.stop_seconds,
    )?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let container = read(&docker, &input.name)?.ok_or_else(|| {
        Failure::new(
            "docker.container_missing",
            format!("{} is missing", input.name),
        )
    })?;
    refuse_auto_remove(
        &input.name,
        if container.auto_remove {
            WhenStopped::Removed
        } else {
            WhenStopped::Kept
        },
    )?;
    // A container that never ran has `0001-01-01T00:00:00Z`, which any run follows.
    let before = started(&container.started_at).ok_or_else(|| {
        Failure::new(
            API_FAILED,
            format!("{}: StartedAt {}", input.name, container.started_at),
        )
    })?;
    let url = format!(
        "/containers/{}/restart?t={}",
        container.id,
        input.stop_seconds.unwrap_or(10)
    );
    match docker.request("POST", &url)? {
        Answer { status: 204, .. } => {}
        other => return Err(unexpected(&url, &other)),
    }
    loop {
        let after = read(&docker, &input.name)?;
        if let Some(after) = &after {
            if after.id == container.id
                && after.status == "running"
                && started(&after.started_at).is_some_and(|run| run > before)
            {
                return Ok(after.started_at.clone());
            }
        }
        if docker.remaining().is_none_or(|left| left <= PAUSE) {
            return Err(Failure::new(
                "docker.restart_unverified",
                format!(
                    "{}: no run newer than {}: {after:?}",
                    input.name, container.started_at
                ),
            ));
        }
        std::thread::sleep(PAUSE);
    }
}

/// `State.StartedAt` as a value that orders runs: the whole seconds, then the nanoseconds.
fn started(text: &str) -> Option<(String, u32)> {
    let parts = STARTED.captures(text)?;
    let fraction = parts.get(2).map_or("", |fraction| fraction.as_str());
    let nanos = format!("{fraction:0<9}").parse().ok()?;
    Some((parts[1].to_owned(), nanos))
}

/// The names of every container, stopped ones included, that carries each of the order's labels with its value, sorted.
/// It changes nothing.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape: no label, a label name or value Docker's filter cannot
/// carry; `docker.api_failed` for a request Docker refuses or answers unexpectedly, or more than 64 containers;
/// `docker.timeout` past the budget.
pub fn container_names(input: &Value) -> Result<Vec<String>, Failure> {
    let input: ListInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if input.labels.is_empty()
        || input.labels.len() > MOST_LABELS
        || input.labels.iter().any(|(name, value)| {
            !label_name(name)
                || name.contains('=')
                || value.is_empty()
                || value
                    .chars()
                    .any(|c| c.is_control() || c == '"' || c == '\\')
        })
    {
        return Err(invalid("labels"));
    }
    // A name only the budget and the socket are checked against.
    target(input.socket.as_deref(), "list", input.timeout_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let filters = serde_json::json!({
        "label": input.labels.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>()
    });
    let url = format!(
        "/containers/json?all=1&filters={}",
        encode(&filters.to_string())
    );
    let answer = docker.request("GET", &url)?;
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    let items = answer
        .body
        .as_array()
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: a list that is not an array")))?;
    if items.len() > MOST_LISTED {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: {} containers", items.len()),
        ));
    }
    let mut names = Vec::new();
    for item in items {
        let name = item
            .pointer("/Names/0")
            .and_then(Value::as_str)
            .and_then(|name| name.strip_prefix('/'))
            .filter(|name| name_ok(name))
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: an entry without a name")))?;
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}

/// One TCP or UDP port binding read from a live container's `HostConfig.PortBindings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublishedPort {
    /// Bound host IPv4/IPv6 address, or empty when Docker binds all interfaces (`0.0.0.0`).
    pub host_ip: String,
    /// Published host port.
    pub host_port: u16,
    /// Target container port.
    pub container_port: u16,
    /// Protocol (`tcp` or `udp`).
    pub protocol: String,
}

/// One mount read from a live container's `Mounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdoptedMount {
    /// `bind`, `volume`, `tmpfs`, etc.
    pub kind: String,
    /// Named volume or host path.
    pub source: String,
    /// Target path inside the container.
    pub target: String,
    /// Whether the mount is read-only.
    pub read_only: bool,
}

/// Read-only inspection of an existing Docker container for in-place adoption.
///
/// Explicitly omits `Config.Env` so container environment secrets never enter inspection output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdoptedContainer {
    /// Full container ID.
    pub id: String,
    /// Container name without the leading slash.
    pub name: String,
    /// Container state (`running`, `exited`, ...).
    pub status: String,
    /// Main process PID (`0` when stopped).
    pub pid: i64,
    /// `State.StartedAt` timestamp.
    pub started_at: String,
    /// `Config.Image`.
    pub image: String,
    /// `HostConfig.RestartPolicy.Name`.
    pub restart_policy: String,
    /// Published host port bindings, sorted.
    pub ports: Vec<PublishedPort>,
    /// Container mounts, sorted by target.
    pub mounts: Vec<AdoptedMount>,
}

#[derive(Debug, Deserialize)]
struct AdoptedInspectRaw {
    #[serde(rename = "Id", default)]
    id: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "State", default)]
    state: Option<AdoptedStateRaw>,
    #[serde(rename = "Config", default)]
    config: Option<AdoptedConfigRaw>,
    #[serde(rename = "HostConfig", default)]
    host_config: Option<AdoptedHostConfigRaw>,
    #[serde(rename = "Mounts", default)]
    mounts: Vec<AdoptedMountRaw>,
}

#[derive(Debug, Deserialize)]
struct AdoptedStateRaw {
    #[serde(rename = "Status", default)]
    status: Option<String>,
    #[serde(rename = "Pid", default)]
    pid: Option<i64>,
    #[serde(rename = "StartedAt", default)]
    started_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdoptedConfigRaw {
    #[serde(rename = "Image", default)]
    image: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdoptedHostConfigRaw {
    #[serde(rename = "PortBindings", default)]
    port_bindings: Option<BTreeMap<String, Option<Vec<PortBindingRaw>>>>,
    #[serde(rename = "RestartPolicy", default)]
    restart_policy: Option<RestartPolicyRaw>,
}

#[derive(Debug, Deserialize)]
struct PortBindingRaw {
    #[serde(rename = "HostIp", default)]
    host_ip: Option<String>,
    #[serde(rename = "HostPort", default)]
    host_port: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RestartPolicyRaw {
    #[serde(rename = "Name", default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AdoptedMountRaw {
    #[serde(rename = "Type", default)]
    kind: String,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    #[serde(rename = "Source", default)]
    source: String,
    #[serde(rename = "Destination", default)]
    destination: String,
    #[serde(rename = "RW", default)]
    rw: Option<bool>,
}

fn parse_adopted_inspect(body: Value, expected_name: &str) -> Result<AdoptedContainer, Failure> {
    let raw: AdoptedInspectRaw = serde_json::from_value(body).map_err(|error| {
        Failure::new(
            API_FAILED,
            format!("{expected_name}: invalid inspect payload: {error}"),
        )
    })?;
    let id = raw
        .id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{expected_name}: missing Id")))?;
    let name = raw
        .name
        .as_deref()
        .and_then(|n| n.strip_prefix('/'))
        .filter(|n| !n.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{expected_name}: missing Name")))?
        .to_owned();
    let state = raw
        .state
        .ok_or_else(|| Failure::new(API_FAILED, format!("{expected_name}: missing State")))?;
    let status = state
        .status
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{expected_name}: missing Status")))?;
    let started_at = state.started_at.unwrap_or_default();
    let pid = state.pid.unwrap_or(0);
    let image = raw
        .config
        .and_then(|c| c.image)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{expected_name}: missing Image")))?;
    let restart_policy = raw
        .host_config
        .as_ref()
        .and_then(|h| h.restart_policy.as_ref())
        .and_then(|r| r.name.clone())
        .unwrap_or_default();
    let mut ports = Vec::new();
    if let Some(bindings) = raw.host_config.and_then(|h| h.port_bindings) {
        for (spec, entries) in bindings {
            let (port_str, proto) = spec.split_once('/').unwrap_or((&spec, "tcp"));
            let Ok(container_port) = port_str.parse::<u16>() else {
                continue;
            };
            for entry in entries.into_iter().flatten() {
                let Some(host_port) = entry
                    .host_port
                    .as_deref()
                    .and_then(|p| p.parse::<u16>().ok())
                else {
                    continue;
                };
                ports.push(PublishedPort {
                    host_ip: entry.host_ip.unwrap_or_default(),
                    host_port,
                    container_port,
                    protocol: proto.to_owned(),
                });
            }
        }
    }
    ports.sort_by(|a, b| {
        (a.host_port, &a.host_ip, a.container_port, &a.protocol).cmp(&(
            b.host_port,
            &b.host_ip,
            b.container_port,
            &b.protocol,
        ))
    });
    let mut mounts: Vec<AdoptedMount> = raw
        .mounts
        .into_iter()
        .map(|m| {
            let source = if m.kind == "volume" {
                m.name.unwrap_or(m.source)
            } else {
                m.source
            };
            AdoptedMount {
                kind: m.kind,
                source,
                target: m.destination,
                read_only: m.rw == Some(false),
            }
        })
        .collect();
    mounts.sort_by(|a, b| a.target.cmp(&b.target));
    Ok(AdoptedContainer {
        id,
        name,
        status,
        pid,
        started_at,
        image,
        restart_policy,
        ports,
        mounts,
    })
}

/// Inspects one existing Docker container read-only for in-place adoption, omitting `Config.Env`.
///
/// # Errors
///
/// `docker.input_invalid` for an invalid container name or budget; `docker.container_missing` when Docker answers 404;
/// `docker.api_failed` or `docker.timeout` on Engine API failure.
pub fn container_inspect_adopted(
    name: &str,
    socket: Option<&str>,
    timeout_seconds: u64,
) -> Result<AdoptedContainer, Failure> {
    target(socket, name, timeout_seconds)?;
    let docker = system(socket, timeout_seconds);
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    if answer.status == 404 {
        return Err(Failure::new(
            "docker.container_missing",
            format!("{name}: container not found"),
        ));
    }
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    parse_adopted_inspect(answer.body, name)
}

/// Lists all Docker container names (running and stopped, up to 256) on the Engine, sorted.
///
/// # Errors
///
/// `docker.input_invalid` for an invalid socket or budget; `docker.api_failed` or `docker.timeout` on Engine API
/// failure.
pub fn container_list_all(
    socket: Option<&str>,
    timeout_seconds: u64,
) -> Result<Vec<String>, Failure> {
    target(socket, "list", timeout_seconds)?;
    let docker = system(socket, timeout_seconds);
    let url = "/containers/json?all=1";
    let answer = docker.request("GET", url)?;
    if answer.status != 200 {
        return Err(unexpected(url, &answer));
    }
    let items = answer
        .body
        .as_array()
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: a list that is not an array")))?;
    if items.len() > 256 {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: {} containers", items.len()),
        ));
    }
    let mut names = Vec::new();
    for item in items {
        if let Some(name) = item
            .pointer("/Names/0")
            .and_then(Value::as_str)
            .and_then(|n| n.strip_prefix('/'))
            .filter(|n| name_ok(n))
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod adopted_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_adopted_inspect_reads_ports_mounts_and_omits_env() {
        let body = json!({
            "Id": "abc123",
            "Name": "/orbit-process-245-services-postgres",
            "State": {"Status": "running", "Pid": 4242, "StartedAt": "2026-12-07T10:00:00Z"},
            "Config": {
                "Image": "postgres:18",
                "Env": ["POSTGRES_PASSWORD=super-secret-never-read"]
            },
            "HostConfig": {
                "RestartPolicy": {"Name": "unless-stopped"},
                "PortBindings": {
                    "5432/tcp": [
                        {"HostIp": "10.44.0.3", "HostPort": "5434"},
                        {"HostIp": "10.0.0.6", "HostPort": "5434"}
                    ]
                }
            },
            "Mounts": [
                {"Type": "volume", "Name": "orbit-services-postgres-data", "Source": "/var/lib/docker/volumes/...", "Destination": "/var/lib/postgresql", "RW": true}
            ]
        });
        let c = parse_adopted_inspect(body, "orbit-process-245-services-postgres").expect("parse");
        assert_eq!(c.id, "abc123");
        assert_eq!(c.name, "orbit-process-245-services-postgres");
        assert_eq!(c.status, "running");
        assert_eq!(c.pid, 4242);
        assert_eq!(c.image, "postgres:18");
        assert_eq!(c.restart_policy, "unless-stopped");
        assert_eq!(c.ports.len(), 2);
        assert_eq!(c.ports[0].host_ip, "10.0.0.6");
        assert_eq!(c.ports[1].host_ip, "10.44.0.3");
        assert_eq!(c.mounts[0].source, "orbit-services-postgres-data");
        assert!(!c.mounts[0].read_only);
        let serialized = serde_json::to_string(&c).expect("json");
        assert!(!serialized.contains("super-secret"));
    }
}

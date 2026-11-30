//! `incus.instance.ensure`: one Incus instance, copied from a snapshot, running, stopped or absent.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::Failure;

/// The socket of a system Incus, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/lib/incus/unix.socket";
/// The instance key that records the snapshot a copy came from, as `<project>/<instance>/<snapshot>`.
pub(crate) const SOURCE_KEY: &str = "user.source_snapshot";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;

/// An Incus project, instance, snapshot or profile name: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").expect("a valid pattern"));
/// An instance name as Incus admits it: a host name label.
static INSTANCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9-]{0,62}$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default, deserialize_with = "nullable")]
    socket: Socket,
    project: String,
    name: String,
    state: State,
    #[serde(default)]
    source: Option<Source>,
    #[serde(default)]
    profiles: Option<Vec<String>>,
    #[serde(default)]
    force: bool,
    timeout_seconds: u64,
    /// The Node folder under which `socket` is resolved, such as another Incus's instance root.
    #[serde(default, deserialize_with = "given")]
    socket_root: Option<String>,
    /// With `source`: instance keys set in the copy's create, and converged and read back on an existing copy.
    #[serde(default, deserialize_with = "map")]
    config: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Stopped,
    Absent,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    project: String,
    instance: String,
    snapshot: String,
}

impl Source {
    fn marker(&self) -> String {
        format!("{}/{}/{}", self.project, self.instance, self.snapshot)
    }
}

/// What the primitive reads of the instance.
struct Found {
    status: String,
    source: Option<String>,
    /// Its own configuration's string values.
    config: BTreeMap<String, String>,
    /// The `ETag` of the read, for a configuration change under it.
    etag: Option<String>,
    /// Whether stopping it deletes it.
    ephemeral: bool,
    /// The custom storage volumes its devices attach, as `<pool>/<volume>`, `dependent` or not.
    volumes: Vec<String>,
}

/// Converges the instance to the order's state and answers the number of changes; a repeat answers 0.
///
/// With `source`, a missing instance is first copied from that snapshot with the order's `profiles`, and an existing one
/// must record that same snapshot. `absent` deletes exactly the named instance in the named project; a running one only with
/// `force`. Every background operation is awaited within `timeout_seconds`.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.instance_missing` for a missing instance without a
/// source; `incus.source_missing` for a source snapshot Incus does not hold; `incus.source_conflict` for an existing instance
/// from another source; `incus.instance_running` for a running instance to remove without `force`;
/// `incus.instance_volumes_attached` for an instance to remove whose devices attach a custom storage volume;
/// `incus.instance_ephemeral` for a running or frozen ephemeral instance ordered `stopped`, which the stop would delete;
/// `incus.instance_state_unsupported` for an instance neither running nor stopped, unless a frozen one is ordered `stopped`
/// with `force`; `incus.api_failed` for a request Incus
/// refuses or answers unexpectedly, or a `socket_root` that is not a folder it can open; `incus.operation_failed` for a background operation that fails;
/// `incus.operation_timeout` for one that outlasts the budget; `incus.readback_mismatch` when the instance does not read
/// back as ordered.
pub fn instance_ensure(input: &Value) -> Result<u32, Failure> {
    let input: Input =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    validate(&input)?;
    let incus = client(
        rooted_socket(&input.socket, input.socket_root.as_deref())?,
        input.socket_root.as_deref(),
        input.timeout_seconds,
    )?;
    let url = format!("/1.0/instances/{}?project={}", input.name, input.project);
    let mut changes = 0;
    let mut found = read(&incus, &url)?;

    if input.state == State::Absent {
        let Some(instance) = found else { return Ok(0) };
        if !instance.volumes.is_empty() {
            return Err(Failure::new("incus.instance_volumes_attached", format!("{url} attaches {}", instance.volumes.join(", "))));
        }
        if instance.status != "Stopped" {
            if !input.force {
                return Err(Failure::new("incus.instance_running", format!("{url} is {}", instance.status)));
            }
            change(&incus, &input, Change::Kill)?;
            changes += 1;
        }
        // Stopping an ephemeral instance deletes it, so the delete runs only while the instance is still there.
        if read(&incus, &url)?.is_some() {
            match incus.request("DELETE", &url, None)? {
                Answer::Error(404, _) => {}
                answer => settle(&incus, answer, &url)?,
            }
            changes += 1;
        }
        return match read(&incus, &url)? {
            None => Ok(changes),
            Some(_) => Err(Failure::new("incus.readback_mismatch", format!("{url} is still there"))),
        };
    }

    match (&found, &input.source) {
        (None, None) => {
            return Err(Failure::new(
                "incus.instance_missing",
                format!("{url} is missing and the order names no source"),
            ))
        }
        (None, Some(source)) => {
            copy(&incus, &input, source)?;
            changes += 1;
            found = read(&incus, &url)?;
        }
        (Some(instance), Some(source))
            if instance.source.as_deref() != Some(source.marker().as_str()) =>
        {
            return Err(Failure::new(
                "incus.source_conflict",
                format!(
                    "{url} records {:?}, the order {}",
                    instance.source,
                    source.marker()
                ),
            ));
        }
        (Some(_), _) => {}
    }

    let instance = found.ok_or_else(|| Failure::new("incus.readback_mismatch", format!("{url} is missing after its copy")))?;
    let status = instance.status.as_str();
    if input.state == State::Stopped && (status == "Running" || status == "Frozen" && input.force) && instance.ephemeral {
        return Err(Failure::new("incus.instance_ephemeral", format!("{url} is ephemeral: stopping it would delete it")));
    }
    let action = match (input.state, status) {
        (State::Running, "Running") | (State::Stopped, "Stopped") => None,
        (State::Running, "Stopped") => Some(Change::Start),
        (State::Stopped, "Running") => Some(if input.force { Change::Kill } else { Change::Stop }),
        // A forced stop also stops a frozen instance, as `incus stop --force` does.
        (State::Stopped, "Frozen") if input.force => Some(Change::Kill),
        _ => {
            return Err(Failure::new(
                "incus.instance_state_unsupported",
                format!("{url} is {status}"),
            ))
        }
    };
    // Every refusal above reads only, so the configuration changes only once the order is known to proceed.
    if let Some(config) = input.config.as_ref().filter(|config| !holds(&instance, config)) {
        configure(&incus, &url, &instance, config)?;
        changes += 1;
    }
    if let Some(action) = action {
        change(&incus, &input, action)?;
        changes += 1;
    }
    let want = if input.state == State::Running { "Running" } else { "Stopped" };
    match read(&incus, &url)? {
        Some(instance) if instance.status == want && input.config.as_ref().is_none_or(|config| holds(&instance, config)) => Ok(changes),
        other => Err(Failure::new(
            "incus.readback_mismatch",
            format!(
                "{url} reads {:?}, not {want}",
                other.map(|found| found.status)
            ),
        )),
    }
}

/// Sets the given keys with one `PATCH` under the `ETag` read, which merges them into the instance's own configuration and
/// leaves every other key and field as it was, then reads the instance back.
fn configure(incus: &NodeSystem, url: &str, instance: &Found, config: &BTreeMap<String, String>) -> Result<(), Failure> {
    let body = json!({"config": config});
    let (answer, _) = incus.send("PATCH", url, Some(&body), instance.etag.as_deref())?;
    settle(incus, answer, url)?;
    match read(incus, url)? {
        Some(instance) if holds(&instance, config) => Ok(()),
        _ => Err(Failure::new("incus.readback_mismatch", format!("{url} does not read back the ordered config"))),
    }
}

/// Whether `config` may set this instance key to this value. The keys form a closed list of resource limits, the boot flag
/// and the proxy environment, each with its value grammar. Every other key refuses: no `security.*`, `raw.*`, `linux.*`,
/// `user.*` or `volatile.*` key, since a privilege, an ID map, a raw LXC line or a kernel module would reach the host.
fn admitted(key: &str, value: &str) -> bool {
    match key {
        "limits.cpu" | "limits.processes" => count(value),
        "limits.memory" | "limits.memory.swap" => size(value),
        "boot.autostart" => matches!(value, "true" | "false"),
        "environment.NO_PROXY" | "environment.no_proxy" => no_proxy(value),
        _ => false,
    }
}

/// A positive whole number without a leading zero, at most nine digits.
fn count(value: &str) -> bool {
    !value.is_empty() && value.len() <= 9 && !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// A size: a positive whole number and a binary unit, such as `8GiB`.
fn size(value: &str) -> bool {
    ["KiB", "MiB", "GiB", "TiB"].iter().any(|unit| value.strip_suffix(unit).is_some_and(count))
}

/// A proxy exclusion list: names, addresses and CIDRs separated by commas, none empty, without white space or control bytes.
fn no_proxy(value: &str) -> bool {
    value.len() <= 4096
        && value.split(',').all(|part| {
            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".:/-_*".contains(&byte))
        })
}

/// Whether the instance's own configuration holds every given key with its value.
fn holds(instance: &Found, config: &BTreeMap<String, String>) -> bool {
    config.iter().all(|(key, value)| instance.config.get(key) == Some(value))
}

pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("incus.input_invalid", detail)
}

/// A field that may be omitted but, when given, must be a string: `null` refuses, unlike an omitted field.
pub(crate) fn given<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// A string map that may be omitted but, when given, must be a map: `null` refuses, unlike an omitted field.
fn map<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    BTreeMap::deserialize(deserializer).map(Some)
}

/// `socket` as the order gives it.
#[derive(Debug, Default)]
pub(crate) enum Socket {
    #[default]
    Omitted,
    Null,
    Path(String),
}

/// Reads `socket`: `null` or a string; an omitted field is [`Socket::Omitted`] by its default.
pub(crate) fn nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Socket, D::Error> {
    Option::<String>::deserialize(deserializer)
        .map(|socket| socket.map_or(Socket::Null, Socket::Path))
}

/// The socket an order names. Without `socket_root`, a `null` socket is the default, as it always was; with one, it refuses.
pub(crate) fn rooted_socket<'a>(
    socket: &'a Socket,
    socket_root: Option<&str>,
) -> Result<Option<&'a str>, Failure> {
    match (socket, socket_root) {
        (Socket::Null, Some(_)) => Err(invalid("socket is null with socket_root")),
        (Socket::Path(path), _) => Ok(Some(path)),
        (Socket::Omitted | Socket::Null, _) => Ok(None),
    }
}

/// `socket_root` spelled lexically, never by following a link: an absolute path, its empty and `.` parts dropped, so `/`,
/// a trailing `/` and repeated separators are fine. A `..` part or a NUL byte refuses.
pub(crate) fn root_path(root: &str) -> Result<String, Failure> {
    if !root.starts_with('/') || root.contains('\0') || root.split('/').any(|part| part == "..") {
        return Err(invalid("socket_root is not an absolute path without .."));
    }
    let parts: Vec<&str> = root
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    Ok(format!("/{}", parts.join("/")))
}

/// Checks what every order of the family names: an absolute socket, one project, one instance and a budget within bounds; and
/// with a `socket_root`, the root's spelling and a plain absolute socket.
pub(crate) fn validate_target(
    socket: Option<&str>,
    socket_root: Option<&str>,
    project: &str,
    name: &str,
    timeout_seconds: u64,
) -> Result<(), Failure> {
    if let Some(socket) = socket {
        if !socket.starts_with('/') || socket.split('/').any(|part| part == "..") {
            return Err(invalid("socket"));
        }
    }
    if let Some(root) = socket_root {
        root_path(root)?;
        let plain = |path: &str| {
            path.starts_with('/')
                && !path.contains('\0')
                && path
                    .split('/')
                    .skip(1)
                    .all(|part| !matches!(part, "" | "." | ".."))
        };
        if !plain(socket.unwrap_or(DEFAULT_SOCKET)) {
            return Err(invalid(
                "the socket under socket_root is not a plain absolute path",
            ));
        }
    }
    if !NAME.is_match(project) || !INSTANCE.is_match(name) {
        return Err(invalid("project or name"));
    }
    if timeout_seconds == 0 || timeout_seconds > MAX_SECONDS {
        return Err(invalid("timeout_seconds"));
    }
    Ok(())
}

/// The client of one order, after its checks: the socket as a Node path, or resolved inside `socket_root`, which a missing or
/// unreadable folder fails `incus.api_failed`.
pub(crate) fn client(
    socket: Option<&str>,
    socket_root: Option<&str>,
    timeout_seconds: u64,
) -> Result<NodeSystem, Failure> {
    let incus = NodeSystem::new(
        socket.unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(timeout_seconds),
    );
    match socket_root {
        None => Ok(incus),
        Some(root) => incus.in_root(&root_path(root)?),
    }
}

fn validate(input: &Input) -> Result<(), Failure> {
    validate_target(
        rooted_socket(&input.socket, input.socket_root.as_deref())?,
        input.socket_root.as_deref(),
        &input.project,
        &input.name,
        input.timeout_seconds,
    )?;
    if let Some(config) = &input.config {
        if input.source.is_none() {
            return Err(invalid("config needs source"));
        }
        if let Some((key, _)) = config.iter().find(|(key, value)| !admitted(key, value)) {
            return Err(invalid(&format!("config key {key:?} is not admitted, or its value does not match the key's grammar")));
        }
    }
    match (&input.source, &input.profiles) {
        (None, None) => Ok(()),
        (Some(_), _) if input.state == State::Absent => Err(invalid("source with absent")),
        (Some(source), Some(profiles))
            if NAME.is_match(&source.project)
                && INSTANCE.is_match(&source.instance)
                && NAME.is_match(&source.snapshot)
                && !profiles.is_empty()
                && profiles.iter().all(|profile| NAME.is_match(profile)) =>
        {
            Ok(())
        }
        _ => Err(invalid("source and profiles")),
    }
}

/// The instance, or `None` when Incus does not hold it.
fn read(incus: &NodeSystem, url: &str) -> Result<Option<Found>, Failure> {
    match incus.send("GET", url, None, None)? {
        (Answer::Sync(metadata), etag) => {
            let status = metadata
                .get("status")
                .and_then(Value::as_str)
                .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no status")))?;
            let source = metadata
                .pointer("/config")
                .and_then(|config| config.get(SOURCE_KEY))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let ephemeral = metadata.get("ephemeral").and_then(Value::as_bool).unwrap_or(false);
            // A device a profile adds counts too, so the expanded devices are read when Incus answers them.
            let devices = metadata.get("expanded_devices").or_else(|| metadata.get("devices")).and_then(Value::as_object);
            let volumes = devices
                .into_iter()
                .flatten()
                .filter(|(_, device)| device.get("type").and_then(Value::as_str) == Some("disk"))
                .filter_map(|(_, device)| {
                    let pool = device.get("pool").and_then(Value::as_str)?;
                    let volume = device.get("source").and_then(Value::as_str)?;
                    Some(format!("{pool}/{volume}"))
                })
                .collect();
            let config = metadata
                .get("config")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
            Ok(Some(Found { status: status.to_owned(), source, config, etag, ephemeral, volumes }))
        }
        (Answer::Error(404, _), _) => Ok(None),
        (other, _) => Err(unexpected(url, &other)),
    }
}

pub(crate) fn unexpected(url: &str, answer: &Answer) -> Failure {
    Failure::new(API_FAILED, format!("{url}: {answer:?}"))
}

/// A change of the instance's run state.
#[derive(Clone, Copy)]
enum Change {
    Start,
    /// A clean shutdown within the budget.
    Stop,
    /// A kill.
    Kill,
}

/// Starts or stops the instance and waits for it.
fn change(incus: &NodeSystem, input: &Input, change: Change) -> Result<(), Failure> {
    let url = format!("/1.0/instances/{}/state?project={}", input.name, input.project);
    let body = match change {
        Change::Start => json!({"action": "start", "force": false}),
        Change::Stop => json!({"action": "stop", "force": false, "timeout": incus.seconds_left()}),
        Change::Kill => json!({"action": "stop", "force": true}),
    };
    settle(incus, incus.request("PUT", &url, Some(&body))?, &url)
}

/// Copies the source snapshot into the named instance, with the source instance's type.
fn copy(incus: &NodeSystem, input: &Input, source: &Source) -> Result<(), Failure> {
    let snapshot = format!(
        "/1.0/instances/{}/snapshots/{}?project={}",
        source.instance, source.snapshot, source.project
    );
    match incus.request("GET", &snapshot, None)? {
        Answer::Sync(_) => {}
        Answer::Error(404, _) => return Err(Failure::new("incus.source_missing", snapshot)),
        other => return Err(unexpected(&snapshot, &other)),
    }
    let origin = format!(
        "/1.0/instances/{}?project={}",
        source.instance, source.project
    );
    let kind = match incus.request("GET", &origin, None)? {
        Answer::Sync(metadata) => metadata
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("container")
            .to_owned(),
        other => return Err(unexpected(&origin, &other)),
    };
    let url = format!("/1.0/instances?project={}", input.project);
    let mut config = input.config.clone().unwrap_or_default();
    config.insert(SOURCE_KEY.to_owned(), source.marker());
    let body = json!({
        "name": input.name,
        "type": kind,
        "profiles": input.profiles,
        "config": config,
        "source": {"type": "copy", "source": format!("{}/{}", source.instance, source.snapshot), "project": source.project},
    });
    settle(incus, incus.request("POST", &url, Some(&body))?, &url)
}

/// Waits for a background operation within the budget; a synchronous success is already settled.
fn settle(incus: &NodeSystem, answer: Answer, url: &str) -> Result<(), Failure> {
    let operation = match answer {
        Answer::Sync(_) => return Ok(()),
        Answer::Async(operation) => operation,
        Answer::Error(..) => return Err(unexpected(url, &answer)),
    };
    let wait = format!("{operation}/wait?timeout={}", incus.seconds_left());
    let metadata = match incus.request("GET", &wait, None)? {
        Answer::Sync(metadata) => metadata,
        other => return Err(unexpected(&wait, &other)),
    };
    match metadata.get("status").and_then(Value::as_str) {
        Some("Success") => Ok(()),
        Some("Failure" | "Cancelled") => Err(Failure::new(
            "incus.operation_failed",
            format!(
                "{url}: {}",
                metadata
                    .get("err")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            ),
        )),
        status => Err(Failure::new(
            TIMEOUT,
            format!("{url}: {operation} is {status:?} at the deadline"),
        )),
    }
}

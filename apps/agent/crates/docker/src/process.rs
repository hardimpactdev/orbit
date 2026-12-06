//! The Docker primitives of a Process container's replacement (`analytics.update`), each on one container by its exact name
//! through the Docker Engine API, never through the `docker` command:
//!
//! - [`container_process_create`] (`docker.container.process.create`): one Process container at a vacant name, from a
//!   pinned image, with its command, ports, mounts, restart policy and labels, started. The environment comes from the
//!   order's sealed box and reaches Docker only as the create request's `Env`.
//! - [`container_oneshot`] (`docker.container.oneshot`): one run-to-completion container from a pinned image. It answers
//!   only the exit code, never the container's output.
//! - [`container_rename`] (`docker.container.rename`): one container, matched by its full ID, moved to another name.
//! - [`container_sweep`] (`docker.container.sweep`): exited one-shot containers of other Operations, removed by ID.
//! - [`image_resolve`] (`docker.image.resolve`): one tag pulled, answering the repository digest it resolved to.
//!
//! Every write first reads what is there: a repeat of the same order finds its own earlier work by name, labels or ID and
//! does not act twice.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{immutable_id, invalid, name_ok, system, target, unexpected};
use crate::create::path_ok;
use crate::image::{digest_ok, reference_ok, repository_ok};
use crate::Failure;

/// How long a one-shot waits between two reads of its state.
const POLL: Duration = if cfg!(test) {
    Duration::from_millis(5)
} else {
    Duration::from_secs(1)
};
/// What a one-shot keeps of its budget for the reads and the removal after the run ends.
const RESERVE: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};
/// The most labels, ports, mounts or arguments one order names.
const MOST: usize = 32;
/// The most environment variables one order carries.
const MOST_ENV: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MountInput {
    source: String,
    target: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Restart {
    No,
    OnFailure,
    Always,
    UnlessStopped,
}

impl Restart {
    fn name(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::OnFailure => "on-failure",
            Self::Always => "always",
            Self::UnlessStopped => "unless-stopped",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    /// `repository@sha256:` and 64 hex digits.
    image: String,
    command: Vec<String>,
    #[serde(default)]
    working_directory: Option<String>,
    restart: Restart,
    /// `[ip:]host:container[/tcp|/udp]`, as `docker run --publish` reads it.
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    mounts: Vec<MountInput>,
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
    /// The sealed environment box; the executor opens it before the primitive runs.
    #[serde(default)]
    sealed: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OneshotInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    image: String,
    command: Vec<String>,
    #[serde(default)]
    mounts: Vec<MountInput>,
    /// The labels that make the container this order's own: a repeat adopts a container of that name only with all of them.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
    #[serde(default)]
    sealed: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameInput {
    #[serde(default)]
    socket: Option<String>,
    from: String,
    to: String,
    /// The full ID of the container to move.
    expected_id: String,
    /// Stop the container before the rename.
    #[serde(default)]
    stop: bool,
    /// Start the container after the rename.
    #[serde(default)]
    start: bool,
    timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SweepInput {
    #[serde(default)]
    socket: Option<String>,
    /// Only containers whose name starts with this text.
    prefix: String,
    /// Only containers that carry this label.
    label: String,
    /// A container whose label has this value belongs to the current Operation and stays.
    keep: String,
    timeout_seconds: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolveInput {
    #[serde(default)]
    socket: Option<String>,
    /// The repository, without tag or digest.
    name: String,
    tag: String,
    timeout_seconds: u64,
}

/// What a read of one container by name finds.
#[derive(Debug, Clone)]
struct Found {
    id: String,
    status: String,
    started_at: String,
    exit_code: Option<i64>,
    image: String,
    labels: BTreeMap<String, String>,
}

fn refuse_nulls(input: &Value) -> Result<(), Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    Ok(())
}

fn argv_ok(args: &[String]) -> bool {
    !args.is_empty()
        && args.len() <= MOST
        && args
            .iter()
            .all(|arg| !arg.is_empty() && arg.len() <= 1024 && !arg.chars().any(char::is_control))
}

fn label_ok(key: &str, value: &str) -> bool {
    !key.is_empty()
        && key.len() <= 256
        && value.len() <= 256
        && !key.chars().any(|c| c.is_whitespace() || c.is_control())
        && !value.chars().any(char::is_control)
}

fn labels_ok(labels: &BTreeMap<String, String>) -> bool {
    !labels.is_empty()
        && labels.len() <= MOST
        && labels.iter().all(|(key, value)| label_ok(key, value))
}

/// The environment the executor opened from the sealed box: `KEY=value` lines with unique, well-formed keys.
fn env_ok(env: &[String]) -> bool {
    let mut keys = BTreeSet::new();
    env.len() <= MOST_ENV
        && env.iter().all(|pair| {
            pair.split_once('=').is_some_and(|(key, value)| {
                let mut bytes = key.bytes();
                matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
                    && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    && !value.contains(['\n', '\r', '\0'])
                    && keys.insert(key.to_owned())
            })
        })
}

fn mounts_body(mounts: &[MountInput]) -> Result<Vec<Value>, Failure> {
    if mounts.len() > MOST {
        return Err(invalid("mounts"));
    }
    let mut seen = BTreeSet::new();
    mounts
        .iter()
        .map(|mount| {
            let bind = mount.source.starts_with('/');
            let source_ok = if bind {
                path_ok(&mount.source)
            } else {
                name_ok(&mount.source)
            };
            if !source_ok || !path_ok(&mount.target) || !seen.insert(mount.target.clone()) {
                return Err(invalid("mounts"));
            }
            Ok(json!({
                "Type": if bind { "bind" } else { "volume" },
                "Source": mount.source,
                "Target": mount.target,
                "ReadOnly": mount.read_only,
            }))
        })
        .collect()
}

/// One `--publish` value: `[ip:]host:container[/proto]`. Answers the container port key, such as `8000/tcp`, and its
/// binding.
fn port(spec: &str) -> Option<(String, Value)> {
    let (address, proto) = match spec.rsplit_once('/') {
        Some((address, proto @ ("tcp" | "udp"))) => (address, proto),
        Some(_) => return None,
        None => (spec, "tcp"),
    };
    let parts: Vec<&str> = address.split(':').collect();
    let (ip, host, container) = match parts.as_slice() {
        [host, container] => ("", *host, *container),
        [ip, host, container] => (*ip, *host, *container),
        _ => return None,
    };
    let number = |text: &str| text.parse::<u16>().ok().filter(|port| *port > 0);
    if !ip.is_empty() && ip.parse::<std::net::Ipv4Addr>().is_err() {
        return None;
    }
    let (host, container) = (number(host)?, number(container)?);
    Some((
        format!("{container}/{proto}"),
        json!({"HostIp": ip, "HostPort": host.to_string()}),
    ))
}

/// Reads one container by its exact name: `None` for Docker's 404. An answer for another name is refused.
fn find(docker: &NodeSystem, name: &str) -> Result<Option<Found>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let body = &answer.body;
    let text = |pointer: &str| {
        body.pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    if text("/Name") != format!("/{name}") {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: an answer for another name"),
        ));
    }
    let id = text("/Id");
    let status = text("/State/Status");
    if !immutable_id(&id) || status.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: no full Id or State.Status"),
        ));
    }
    let labels = body
        .pointer("/Config/Labels")
        .and_then(Value::as_object)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Found {
        id,
        status,
        started_at: text("/State/StartedAt"),
        exit_code: body.pointer("/State/ExitCode").and_then(Value::as_i64),
        image: text("/Config/Image"),
        labels,
    }))
}

/// Whether `found` carries every label of `labels` with the same value.
fn carries(found: &Found, labels: &BTreeMap<String, String>) -> bool {
    labels
        .iter()
        .all(|(key, value)| found.labels.get(key) == Some(value))
}

fn post(docker: &NodeSystem, url: &str) -> Result<(), Failure> {
    match docker.request("POST", url)? {
        Answer {
            status: 204 | 304, ..
        } => Ok(()),
        other => Err(unexpected(url, &other)),
    }
}

/// Whether a removal may take a running container.
#[derive(Clone, Copy)]
enum Removal {
    /// Only a stopped container: a running one fails.
    Stopped,
    /// Also a running one, which Docker kills first.
    Forced,
}

fn delete(docker: &NodeSystem, id: &str, removal: Removal) -> Result<u32, Failure> {
    let force = matches!(removal, Removal::Forced);
    let url = format!("/containers/{id}?v=false&force={force}");
    match docker.request("DELETE", &url)? {
        Answer { status: 204, .. } => Ok(1),
        Answer { status: 404, .. } => Ok(0),
        other => Err(unexpected(&url, &other)),
    }
}

fn create(docker: &NodeSystem, name: &str, body: &Value) -> Result<String, Failure> {
    let url = format!("/containers/create?name={}", encode(name));
    let bytes = serde_json::to_vec(body).map_err(|_| {
        Failure::new(
            API_FAILED,
            format!("{url}: the request could not be encoded"),
        )
    })?;
    match docker.request_json("POST", &url, &bytes)? {
        Answer { status: 201, body } => body
            .get("Id")
            .and_then(Value::as_str)
            .filter(|id| immutable_id(id))
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: HTTP 201 with no Id"))),
        Answer { status: 409, .. } => Err(Failure::new("docker.container_exists", name.to_owned())),
        // The status only: Docker's message may quote the request.
        Answer { status, .. } => Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}"))),
    }
}

/// Starts a container this order made; a refused start removes it again, so a failure leaves nothing of this order.
fn start_own(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    if let Err(error) = post(docker, &format!("/containers/{id}/start")) {
        let _ = delete(docker, id, Removal::Forced);
        return Err(error);
    }
    Ok(())
}

/// Creates one Process container at a vacant name and starts it. Answers `{"id","started_at"}` of its run.
///
/// A container of that name with every ordered label and the ordered image is this order's own earlier work: it is
/// started when it is not running and answered. Any other container of that name refuses the order.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape or an environment that is not `KEY=value` lines;
/// `docker.container_exists` for another container at the name; `docker.api_failed` for a request Docker refuses;
/// `docker.timeout` past the budget; `docker.readback_mismatch` when the container does not read back running with its
/// labels.
pub fn container_process_create(input: &Value, env: &[String]) -> Result<Value, Failure> {
    refuse_nulls(input)?;
    let input: ProcessInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !reference_ok(&input.image)
        || !argv_ok(&input.command)
        || input
            .working_directory
            .as_deref()
            .is_some_and(|path| !path_ok(path))
        || !labels_ok(&input.labels)
        || input.ports.len() > MOST
        || !env_ok(env)
        || input.sealed.as_deref().is_some_and(str::is_empty)
    {
        return Err(invalid("process container"));
    }
    let mut bindings: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for spec in &input.ports {
        let (key, binding) = port(spec).ok_or_else(|| invalid("ports"))?;
        bindings.entry(key).or_default().push(binding);
    }
    let mounts = mounts_body(&input.mounts)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let id = match find(&docker, &input.name)? {
        Some(found) if carries(&found, &input.labels) && found.image == input.image => {
            if found.status != "running" {
                post(&docker, &format!("/containers/{}/start", found.id))?;
            }
            found.id
        }
        Some(_) => return Err(Failure::new("docker.container_exists", input.name.clone())),
        None => {
            let exposed: BTreeMap<&String, Value> =
                bindings.keys().map(|key| (key, json!({}))).collect();
            let mut body = json!({
                "Image": input.image,
                "Cmd": input.command,
                "Env": env,
                "Labels": input.labels,
                "ExposedPorts": exposed,
                "HostConfig": {
                    "Mounts": mounts,
                    "PortBindings": bindings,
                    "RestartPolicy": {"Name": input.restart.name(), "MaximumRetryCount": 0},
                    "AutoRemove": false,
                },
            });
            if let Some(directory) = &input.working_directory {
                body["WorkingDir"] = json!(directory);
            }
            let id = create(&docker, &input.name, &body)?;
            start_own(&docker, &id)?;
            id
        }
    };
    match find(&docker, &input.name)? {
        Some(found)
            if found.id == id && found.status == "running" && carries(&found, &input.labels) =>
        {
            Ok(json!({"id": found.id, "started_at": found.started_at}))
        }
        _ => Err(Failure::new("docker.readback_mismatch", input.name)),
    }
}

/// Runs one container to completion and answers `{"exit_code"}`; the container is then removed by its ID. Nothing the
/// container wrote reaches the answer.
///
/// A container of that name with every ordered label is this order's earlier run: a repeat waits for it rather than run
/// again. A run still going when the budget ends stays as it is and answers `docker.oneshot_running`: it is never stopped.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_exists` for another container at the
/// name; `docker.oneshot_running` for a run that outlives the budget; `docker.api_failed` for a request Docker refuses;
/// `docker.timeout` past the budget.
pub fn container_oneshot(input: &Value, env: &[String]) -> Result<Value, Failure> {
    refuse_nulls(input)?;
    let input: OneshotInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !reference_ok(&input.image)
        || !argv_ok(&input.command)
        || !labels_ok(&input.labels)
        || !env_ok(env)
        || input.sealed.as_deref().is_some_and(str::is_empty)
    {
        return Err(invalid("one-shot container"));
    }
    let mounts = mounts_body(&input.mounts)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let id = match find(&docker, &input.name)? {
        Some(found) if carries(&found, &input.labels) => {
            if found.status == "created" {
                start_own(&docker, &found.id)?;
            }
            found.id
        }
        Some(_) => return Err(Failure::new("docker.container_exists", input.name.clone())),
        None => {
            let body = json!({
                "Image": input.image,
                "Cmd": input.command,
                "Env": env,
                "Labels": input.labels,
                "HostConfig": {"Mounts": mounts, "AutoRemove": false, "RestartPolicy": {"Name": "no"}},
            });
            let id = create(&docker, &input.name, &body)?;
            start_own(&docker, &id)?;
            id
        }
    };
    loop {
        let found = find(&docker, &input.name)?
            .filter(|found| found.id == id)
            .ok_or_else(|| {
                Failure::new(API_FAILED, format!("{}: the run went away", input.name))
            })?;
        if matches!(found.status.as_str(), "exited" | "dead") {
            let code = found.exit_code.ok_or_else(|| {
                Failure::new(API_FAILED, format!("{}: no State.ExitCode", input.name))
            })?;
            delete(&docker, &id, Removal::Stopped)?;
            return Ok(json!({"exit_code": code}));
        }
        if docker.remaining().is_none_or(|left| left <= RESERVE + POLL) {
            return Err(Failure::new(
                "docker.oneshot_running",
                format!("{} is still {}", input.name, found.status),
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// Moves the container with the expected full ID from `from` to `to`, stopping it first or starting it after when ordered.
/// It reads both names before it acts: a container already at `to` with that ID is the move done before, and only its
/// state is converged. Answers the number of changes.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.container_missing` when neither name holds the
/// container; `docker.container_id_mismatch` for another container at `from`; `docker.container_exists` for another
/// container at `to`; `docker.api_failed` for a request Docker refuses; `docker.timeout` past the budget;
/// `docker.readback_mismatch` when the container does not read back at `to` in the ordered state.
pub fn container_rename(input: &Value) -> Result<u32, Failure> {
    refuse_nulls(input)?;
    let input: RenameInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.from, input.timeout_seconds)?;
    if !name_ok(&input.to)
        || input.from == input.to
        || !immutable_id(&input.expected_id)
        || (input.stop && input.start)
    {
        return Err(invalid("rename"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let id = input.expected_id.as_str();
    let at_from = find(&docker, &input.from)?;
    let at_to = find(&docker, &input.to)?;
    let mut changes = 0;
    match (&at_from, &at_to) {
        (Some(found), None) if found.id == id => {
            if input.stop && found.status == "running" {
                post(&docker, &format!("/containers/{id}/stop?t=30"))?;
                changes += 1;
            }
            post(
                &docker,
                &format!("/containers/{id}/rename?name={}", encode(&input.to)),
            )?;
            changes += 1;
        }
        (Some(found), Some(_)) if found.id == id => {
            return Err(Failure::new("docker.container_exists", input.to.clone()));
        }
        (_, Some(found)) if found.id == id => {}
        (Some(_), _) => {
            return Err(Failure::new(
                "docker.container_id_mismatch",
                input.from.clone(),
            ))
        }
        (None, Some(_)) => return Err(Failure::new("docker.container_exists", input.to.clone())),
        (None, None) => return Err(Failure::new("docker.container_missing", input.from.clone())),
    }
    let moved = find(&docker, &input.to)?
        .filter(|found| found.id == id)
        .ok_or_else(|| Failure::new("docker.readback_mismatch", input.to.clone()))?;
    if input.start && moved.status != "running" {
        post(&docker, &format!("/containers/{id}/start"))?;
        changes += 1;
    }
    if input.stop && moved.status == "running" {
        post(&docker, &format!("/containers/{id}/stop?t=30"))?;
        changes += 1;
    }
    let settled = find(&docker, &input.to)?.filter(|found| found.id == id);
    let state_ok = settled.as_ref().is_some_and(|found| {
        (!input.start || found.status == "running") && (!input.stop || found.status != "running")
    });
    if !state_ok {
        return Err(Failure::new("docker.readback_mismatch", input.to));
    }
    Ok(changes)
}

/// Removes, by ID, every stopped container whose name starts with `prefix` and that carries `label` with a value other than
/// `keep`: one-shot runs of earlier Operations, whose configuration still holds their environment. A running one stays.
/// Answers the number removed.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.api_failed` for a request Docker refuses;
/// `docker.timeout` past the budget.
pub fn container_sweep(input: &Value) -> Result<u32, Failure> {
    refuse_nulls(input)?;
    let input: SweepInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(
        input.socket.as_deref(),
        &input.prefix,
        input.timeout_seconds,
    )?;
    if input.prefix.len() < 8 || !label_ok(&input.label, &input.keep) || input.keep.is_empty() {
        return Err(invalid("sweep"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let filters = json!({"label": [input.label]}).to_string();
    let url = format!("/containers/json?all=1&filters={}", encode(&filters));
    let answer = docker.request("GET", &url)?;
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    let items = answer
        .body
        .as_array()
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: a list that is not an array")))?;
    let mut removed = 0;
    for item in items {
        let named = item["Names"].as_array().is_some_and(|names| {
            names.iter().filter_map(Value::as_str).any(|name| {
                name.strip_prefix('/')
                    .is_some_and(|name| name.starts_with(&input.prefix))
            })
        });
        let owner = item["Labels"][&input.label].as_str();
        let stopped = matches!(item["State"].as_str(), Some("exited" | "created" | "dead"));
        let Some(id) = item["Id"].as_str().filter(|id| immutable_id(id)) else {
            continue;
        };
        if named && owner.is_some_and(|owner| owner != input.keep) && stopped {
            removed += delete(&docker, id, Removal::Stopped)?;
        }
    }
    Ok(removed)
}

/// Pulls `name:tag` and answers `{"digest"}`: the repository digest Docker recorded for it, which for a multi-platform tag
/// is the index digest.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.pull_failed` when the registry has no such tag
/// or the pull fails; `docker.api_failed` for another request Docker refuses; `docker.timeout` past the budget;
/// `docker.readback_mismatch` when the pulled image names no digest of that repository.
pub fn image_resolve(input: &Value) -> Result<Value, Failure> {
    refuse_nulls(input)?;
    let input: ResolveInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if input.socket.as_deref().is_some_and(|socket| {
        !socket.starts_with('/') || socket.split('/').any(|part| part == "..")
    }) || input.timeout_seconds == 0
        || input.timeout_seconds > 600
    {
        return Err(invalid("budget"));
    }
    let tag_ok = !input.tag.is_empty()
        && input.tag.len() <= 128
        && input
            .tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !input.tag.starts_with(['.', '-']);
    if !repository_ok(&input.name) || !tag_ok {
        return Err(invalid("image"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    docker.pull(&format!(
        "/images/create?fromImage={}&tag={}",
        encode(&input.name),
        encode(&input.tag)
    ))?;
    let url = format!(
        "/images/{}/json",
        encode(&format!("{}:{}", input.name, input.tag))
    );
    let answer = docker.request("GET", &url)?;
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    let prefix = format!("{}@", input.name);
    let digest = answer
        .body
        .pointer("/RepoDigests")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|held| held.strip_prefix(&prefix))
        .find(|digest| digest_ok(digest))
        .ok_or_else(|| {
            Failure::new(
                "docker.readback_mismatch",
                format!("{}:{} has no digest", input.name, input.tag),
            )
        })?;
    Ok(json!({"digest": digest}))
}

#[cfg(test)]
#[path = "process_tests.rs"]
mod tests;

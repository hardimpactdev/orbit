//! The `create` input of `docker.container.ensure`: one container from a pinned image.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{
    invalid, name_ok, refuse_auto_remove, system, target, unexpected, WhenStopped,
};
use crate::image::reference_ok;
use crate::Failure;
use orbit_proto::docker::path_ok;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Converge,
    /// `repository@sha256:` and 64 hex digits. Docker receives this same reference as `Image`.
    image: String,
    #[serde(default)]
    mounts: Vec<MountInput>,
    /// Absolute path of a mode `0600` file. Its bytes never leave this function except as the create request's `Env`.
    #[serde(default)]
    env: Option<String>,
    /// TCP ports published on the node. Named, they must match exactly; left out, they are not compared.
    #[serde(default)]
    ports: Option<Vec<PortInput>>,
    /// Docker's restart policy: `no`, `always` or `unless-stopped`. Left out, it is not compared.
    #[serde(default)]
    restart: Option<String>,
    /// Labels the container carries, such as its owner. Named, each must be on the container; others may be too.
    #[serde(default)]
    labels: Option<BTreeMap<String, String>>,
    /// Command arguments (`Config.Cmd`). Left out, the image's default command is used and not compared.
    #[serde(default)]
    command: Option<Vec<String>>,
    /// Working directory inside the container (`Config.WorkingDir`). Left out, not compared.
    #[serde(default)]
    working_dir: Option<String>,
    timeout_seconds: u64,
    create: bool,
}

/// One TCP port of the container published on one node address.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PortInput {
    /// An IP address of the node, such as `127.0.0.1`.
    host_ip: String,
    host_port: u16,
    container_port: u16,
}

/// A published port: node address, node port, container port.
type Port = (String, u16, u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Converge {
    Running,
    Stopped,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MountInput {
    #[serde(rename = "type")]
    kind: MountKind,
    source: String,
    target: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MountKind {
    Bind,
    Volume,
}

#[derive(Clone, PartialEq, Eq)]
struct Mount {
    kind: MountKind,
    source: String,
    target: String,
    read_only: bool,
}

struct Spec {
    id: String,
    status: String,
    auto_remove: bool,
    image: String,
    config_image: String,
    mounts: Vec<Mount>,
    env: Vec<String>,
    ports: BTreeSet<Port>,
    restart: String,
    labels: BTreeMap<String, String>,
    command: Vec<String>,
    working_dir: String,
}

struct Want<'a> {
    name: &'a str,
    /// The pinned `repository@digest` the order named.
    image: &'a str,
    state: Converge,
    mounts: &'a [Mount],
    /// Destinations the image declares with `VOLUME` and the order does not mount itself.
    declared: &'a BTreeSet<String>,
    env: Option<&'a [String]>,
    ports: Option<&'a BTreeSet<Port>>,
    restart: Option<&'a str>,
    labels: Option<&'a BTreeMap<String, String>>,
    command: Option<&'a [String]>,
    working_dir: Option<&'a str>,
}

/// `O_NOFOLLOW`: a link in the env file's place is never followed.
const NOFOLLOW: i32 = 0o400_000;
/// `O_NONBLOCK`: opening a fifo does not wait for another writer.
const NONBLOCK: i32 = 0o4_000;

/// Creates or converges one container when the order sets `create`. A repeat that already matches answers 0.
///
/// Mounts and the env file are checked before any request, so a bad mount does not replace a container. Create sends
/// the order's `repository@digest` as `Image`, the reference Docker resolves when the config digest differs. A
/// replacement is created, and started when the order wants it running, under another name while the current container
/// stays. The current container is then
/// parked under a backup name. It stays, writable layer included, until the replacement reads back as ordered, and
/// only then is it removed. A failed read-back puts it back on the ordered name, starts it again when it was running,
/// and deletes the replacement. Env values are read from the named file and sent only as the create body's `Env`.
/// They are not written into an error.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape, including an env file that is not mode `0600`;
/// `docker.mount_invalid` for a mount this host cannot use; `docker.container_auto_remove` before a replace or a state
/// change, and `docker.container_state_unsupported` for a container Docker is removing or a `dead` one that only a
/// replacement can change; `docker.api_failed` when Docker refuses a
/// request; `docker.timeout` past the budget; `docker.readback_mismatch` when the container does not read back as ordered.
pub(crate) fn ensure(input: &Value) -> Result<u32, Failure> {
    let update = update(input)?;
    if let Some(held) = update.held {
        held.commit()?;
    }
    Ok(update.changes)
}

/// The answer of [`update`]: the number of changes, and the previous container when a replacement now holds its name.
#[derive(Debug)]
pub struct Update {
    /// 0 when the container already matched, else 1.
    pub changes: u32,
    /// The previous container, stopped and parked under a backup name, until [`Held::commit`] or [`Held::restore`].
    pub held: Option<Held>,
}

/// A previous container parked beside its replacement.
#[derive(Debug)]
pub struct Held {
    socket: Option<String>,
    timeout_seconds: u64,
    name: String,
    backup: Backup,
}

impl Held {
    /// The replacement stays: the parked container is removed, its volumes kept.
    ///
    /// # Errors
    ///
    /// `docker.api_failed` or `docker.timeout` when the removal fails; the parked container then stays.
    pub fn commit(self) -> Result<(), Failure> {
        remove(
            &system(self.socket.as_deref(), self.timeout_seconds),
            &self.backup.id,
        )
    }

    /// The previous container comes back: the replacement is stopped and removed, the parked container takes the name
    /// again with its id, settings and writable layer, and starts when it was running.
    ///
    /// # Errors
    ///
    /// `docker.readback_mismatch` when the name does not hold the previous container afterwards, or it does not run as
    /// it did.
    pub fn restore(self) -> Result<(), Failure> {
        let docker = system(self.socket.as_deref(), self.timeout_seconds);
        restore_backup(&docker, &self.name, &self.backup);
        match read_spec(&docker, &self.name)? {
            Some(found)
                if found.id == self.backup.id && self.backup.previous.matches(&found.status) =>
            {
                Ok(())
            }
            other => Err(Failure::new(
                "docker.readback_mismatch",
                format!(
                    "{} reads {:?}, not the previous container",
                    self.name,
                    other.map(|f| f.status)
                ),
            )),
        }
    }
}

/// As [`ensure`], but a replaced container stays parked, stopped, until the caller commits or restores it: an upgrade
/// checks the replacement first.
///
/// # Errors
///
/// As [`ensure`].
pub fn update(input: &Value) -> Result<Update, Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let input: CreateInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !input.create {
        return Err(invalid("create must be true"));
    }
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !reference_ok(&input.image) {
        return Err(invalid("image"));
    }
    let mounts = checked_mounts(&input.mounts)?;
    let ports = input.ports.as_deref().map(checked_ports).transpose()?;
    if input
        .restart
        .as_deref()
        .is_some_and(|policy| !matches!(policy, "no" | "always" | "unless-stopped"))
    {
        return Err(invalid("restart"));
    }
    if input.labels.as_ref().is_some_and(|labels| {
        labels.len() > 32
            || labels.keys().any(|k| !label_key_ok(k))
            || labels.values().any(|v| v.len() > 256 || v.contains('\0'))
    }) {
        return Err(invalid("labels"));
    }
    if input.command.as_ref().is_some_and(|cmd| {
        cmd.is_empty()
            || cmd.len() > 64
            || cmd.iter().any(|arg| arg.len() > 1024 || arg.contains('\0'))
    }) {
        return Err(invalid("command"));
    }
    if input.working_dir.as_deref().is_some_and(|dir| {
        !dir.starts_with('/') || dir.len() > 1024 || dir.contains(['\0', '\r', '\n'])
    }) {
        return Err(invalid("working_dir"));
    }
    let env = input.env.as_deref().map(read_env).transpose()?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let declared = image_volumes(&docker, &input.image)?;
    let want = Want {
        name: &input.name,
        image: &input.image,
        state: input.state,
        mounts: &mounts,
        declared: &declared,
        env: env.as_deref(),
        ports: ports.as_ref(),
        restart: input.restart.as_deref(),
        labels: input.labels.as_ref(),
        command: input.command.as_deref(),
        working_dir: input.working_dir.as_deref(),
    };
    let found = read_spec(&docker, want.name)?;
    let (changes, backup) = match &found {
        None => {
            make(&docker, &want)?;
            (1, None)
        }
        Some(found) if settled(found, &want) => (0, None),
        Some(found) if differs(found, &want) => (1, Some(replace(&docker, &want, found)?)),
        Some(found) => {
            move_state(&docker, &want, found)?;
            (1, None)
        }
    };
    if let Err(error) = confirm(&docker, &want) {
        if let Some(backup) = backup {
            restore_backup(&docker, want.name, &backup);
        }
        return Err(error);
    }
    Ok(Update {
        changes,
        held: backup.map(|backup| Held {
            socket: input.socket.clone(),
            timeout_seconds: input.timeout_seconds,
            name: input.name.clone(),
            backup,
        }),
    })
}

/// A label key: 1 to 128 characters of letters, digits, `.`, `-` and `_`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvNamesInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    timeout_seconds: u64,
}

/// The names of the variables in the environment of the container of exactly that name, in its order, or `None` when
/// Docker holds no such container. The values never leave this function, so a caller can see that a container still
/// carries a password variable without reading the password.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.api_failed` for a request Docker refuses or
/// answers unexpectedly, or an answer for another name; `docker.timeout` past the budget.
pub fn env_names(input: &Value) -> Result<Option<Vec<String>>, Failure> {
    let input: EnvNamesInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    Ok(read_spec(&docker, &input.name)?.map(|spec| {
        spec.env
            .iter()
            .map(|pair| {
                pair.split_once('=')
                    .map_or(pair.as_str(), |(name, _)| name)
                    .to_owned()
            })
            .collect()
    }))
}

/// Non-secret metadata of an existing container: its named volume mounts (`(source, target)`) and
/// labels. Environment values never leave [`read_spec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerMeta {
    /// The container's full ID.
    pub id: String,
    /// Named Docker volume mounts on the container as `(source, target)` pairs.
    pub volume_mounts: Vec<(String, String)>,
    /// Container labels as key-value pairs.
    pub labels: BTreeMap<String, String>,
}

/// Reads the full ID, named volume mounts and labels of the container of exactly `name`, or `None` when
/// Docker holds no such container.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.api_failed` for a
/// request Docker refuses or answers unexpectedly; `docker.timeout` past the budget.
pub fn container_meta(input: &Value) -> Result<Option<ContainerMeta>, Failure> {
    let input: EnvNamesInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    Ok(read_spec(&docker, &input.name)?.map(|spec| ContainerMeta {
        id: spec.id,
        volume_mounts: spec
            .mounts
            .into_iter()
            .filter(|m| m.kind == MountKind::Volume)
            .map(|m| (m.source, m.target))
            .collect(),
        labels: spec.labels,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    new_name: String,
    timeout_seconds: u64,
}

/// Renames an existing container in place (`POST /containers/{id}/rename?name={new_name}`).
/// Answers `true` when renamed, or `false` when `name` was not found.
///
/// # Errors
///
/// `docker.input_invalid` for an invalid or identical name; `docker.api_failed` when Docker refuses
/// the rename; `docker.timeout` past the budget.
pub fn container_rename(input: &Value) -> Result<bool, Failure> {
    let input: RenameInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !name_ok(&input.new_name) || input.new_name == input.name {
        return Err(invalid("new_name"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let Some(spec) = read_spec(&docker, &input.name)? else {
        return Ok(false);
    };
    rename(&docker, &spec.id, &input.new_name)?;
    Ok(true)
}

fn label_key_ok(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
}

fn settled(found: &Spec, want: &Want<'_>) -> bool {
    !differs(found, want) && status_ok(&found.status, want.state)
}

fn differs(found: &Spec, want: &Want<'_>) -> bool {
    drift(found, want).is_some()
}

fn drift(found: &Spec, want: &Want<'_>) -> Option<&'static str> {
    if found.image != want.image && found.config_image != want.image {
        return Some("image differs");
    }
    if !mounts_match(&found.mounts, want.mounts, want.declared) {
        return Some("mounts differ");
    }
    if !env_matches(&found.env, want.env) {
        return Some("env differs");
    }
    if want.ports.is_some_and(|ports| *ports != found.ports) {
        return Some("ports differ");
    }
    if want.restart.is_some_and(|policy| policy != found.restart) {
        return Some("restart policy differs");
    }
    if want
        .labels
        .is_some_and(|labels| labels.iter().any(|(k, v)| found.labels.get(k) != Some(v)))
    {
        return Some("labels differ");
    }
    if want
        .command
        .is_some_and(|cmd| cmd != found.command.as_slice())
    {
        return Some("command differs");
    }
    if want.working_dir.is_some_and(|dir| dir != found.working_dir) {
        return Some("working_dir differs");
    }
    None
}

/// The ports, each once, on an IP address of the node and non-zero ports.
fn checked_ports(ports: &[PortInput]) -> Result<BTreeSet<Port>, Failure> {
    let mut out = BTreeSet::new();
    for port in ports {
        if port.host_ip.parse::<std::net::IpAddr>().is_err()
            || port.host_port == 0
            || port.container_port == 0
            || !out.insert((port.host_ip.clone(), port.host_port, port.container_port))
        {
            return Err(invalid("ports"));
        }
    }
    Ok(out)
}

/// Whether the container publishes a node port, which only one container can bind at a time.
fn publishes(want: &Want<'_>) -> bool {
    want.ports.is_some_and(|ports| !ports.is_empty())
}

fn status_ok(status: &str, state: Converge) -> bool {
    match state {
        Converge::Running => status == "running",
        Converge::Stopped => status == "exited" || status == "created",
    }
}

/// Explicit mounts match as a set. A `VOLUME` destination the order does not mount is the anonymous volume Docker
/// adds, so it is not drift and a repeat keeps that volume's data.
fn mounts_match(found: &[Mount], want: &[Mount], declared: &BTreeSet<String>) -> bool {
    if want.iter().any(|mount| !found.contains(mount)) {
        return false;
    }
    let ordered: BTreeSet<&str> = want.iter().map(|mount| mount.target.as_str()).collect();
    if found
        .iter()
        .any(|mount| !ordered.contains(mount.target.as_str()) && !implicit_volume(mount, declared))
    {
        return false;
    }
    declared
        .iter()
        .filter(|target| !ordered.contains(target.as_str()))
        .all(|target| found.iter().filter(|mount| mount.target == *target).count() == 1)
}

fn implicit_volume(mount: &Mount, declared: &BTreeSet<String>) -> bool {
    mount.kind == MountKind::Volume && !mount.read_only && declared.contains(&mount.target)
}

fn env_matches(found: &[String], want: Option<&[String]>) -> bool {
    let Some(want) = want else { return true };
    want.iter().all(|pair| found.contains(pair))
}

fn replace(docker: &NodeSystem, want: &Want<'_>, found: &Spec) -> Result<Backup, Failure> {
    let when_stopped = if found.auto_remove {
        WhenStopped::Removed
    } else {
        WhenStopped::Kept
    };
    refuse_auto_remove(want.name, when_stopped)?;
    // A container in any settled state is replaced; only one Docker is removing already has no future.
    if found.status == "removing" {
        return Err(unsupported(want.name, &found.status));
    }
    // The current container keeps its name until Docker has accepted the replacement, and its writable layer until
    // that replacement reads back.
    let staged = stand_in(&found.id, StandIn::Next)?;
    let new_id = create_only(docker, want, &staged)?;
    // A replacement that publishes a node port cannot start while the current container holds it: it starts after the
    // swap, and the read-back puts the current container back when it does not run.
    let start_late = publishes(want);
    if want.state == Converge::Running && !start_late {
        if let Err(error) = post(docker, &format!("/containers/{new_id}/start")) {
            let _ = discard(docker, &new_id);
            return Err(error);
        }
    }
    let previous = move_into_place(docker, want, found, &new_id)?;
    if want.state == Converge::Running && start_late {
        let _ = post(docker, &format!("/containers/{new_id}/start"));
    }
    Ok(Backup {
        id: found.id.clone(),
        previous,
        replacement: new_id,
    })
}

/// The previous container, renamed aside and still present, and the replacement that now holds the ordered name.
#[derive(Debug)]
struct Backup {
    id: String,
    previous: PreviousRun,
    replacement: String,
}

/// Which name a container takes while another still holds the ordered name.
#[derive(Clone, Copy)]
enum StandIn {
    /// The replacement, created and validated before the current container is touched.
    Next,
    /// The current container, renamed aside so the replacement can take the ordered name.
    Previous,
}

/// A container name derived from `id` that is not the ordered name.
fn stand_in(id: &str, kind: StandIn) -> Result<String, Failure> {
    let marker = match kind {
        StandIn::Next => 's',
        StandIn::Previous => 'b',
    };
    let mut name = String::new();
    name.push(marker);
    for character in id.chars() {
        if name.len() == 64 {
            break;
        }
        if character.is_ascii_alphanumeric() {
            name.push(character.to_ascii_lowercase());
        }
    }
    if !name_ok(&name) {
        return Err(Failure::new(
            API_FAILED,
            "the container id cannot stage a replacement".to_owned(),
        ));
    }
    Ok(name)
}

/// Stops and removes a staged container. The ordered container is not this id.
fn discard(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    let _ = post(docker, &format!("/containers/{id}/stop"));
    remove(docker, id)
}

fn remove(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    let url = format!("/containers/{id}?v=false&force=false");
    match docker.request("DELETE", &url)? {
        Answer {
            status: 204 | 404, ..
        } => Ok(()),
        other => Err(unexpected(&url, &other)),
    }
}

fn rename(docker: &NodeSystem, id: &str, name: &str) -> Result<(), Failure> {
    post(
        docker,
        &format!("/containers/{id}/rename?name={}", encode(name)),
    )
}

/// How the current container was running before a swap. A failure starts it again when it was running or
/// restarting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviousRun {
    Running,
    /// Docker's restart policy was starting it again after it exited: a crash loop.
    Restarting,
    Idle,
}

impl PreviousRun {
    fn of(status: &str) -> Self {
        match status {
            "running" => Self::Running,
            "restarting" => Self::Restarting,
            _ => Self::Idle,
        }
    }

    /// Whether `status` is how the container ran before. A crash-looping container that starts again may run or be
    /// between runs.
    fn matches(self, status: &str) -> bool {
        match self {
            Self::Running => status == "running",
            Self::Restarting => matches!(status, "running" | "restarting"),
            Self::Idle => true,
        }
    }
}

/// Whether a container that read `before` runs as before when it reads `now`, after a failed replace put it back
/// ([`PreviousRun::matches`]): a crash-looping one may run or be between runs, and a paused one comes back stopped.
pub fn restored_as_before(before: &str, now: &str) -> bool {
    PreviousRun::of(before).matches(now)
}

fn restore_run(docker: &NodeSystem, id: &str, previous: PreviousRun) {
    if previous != PreviousRun::Idle {
        let _ = post(docker, &format!("/containers/{id}/start"));
    }
}

/// Moves the accepted replacement onto the ordered name and parks the previous container under a backup name.
/// Any failure before that swap completes puts the previous container back on the ordered name and, when it was
/// running, starts it again. The parked container is removed only after the replacement's read-back succeeds.
fn move_into_place(
    docker: &NodeSystem,
    want: &Want<'_>,
    old: &Spec,
    new_id: &str,
) -> Result<PreviousRun, Failure> {
    let backup = stand_in(&old.id, StandIn::Previous)?;
    let previous = PreviousRun::of(&old.status);
    // A running, crash-looping or paused container stops before it is parked, so it frees its ports and Docker's
    // restart policy does not start it again under the backup name. A paused one comes back stopped.
    if matches!(old.status.as_str(), "running" | "restarting" | "paused") {
        if let Err(error) = post(docker, &format!("/containers/{}/stop", old.id)) {
            let _ = discard(docker, new_id);
            return Err(error);
        }
    }
    if let Err(error) = rename(docker, &old.id, &backup) {
        restore_run(docker, &old.id, previous);
        let _ = discard(docker, new_id);
        return Err(error);
    }
    if let Err(error) = rename(docker, new_id, want.name) {
        let _ = rename(docker, &old.id, want.name);
        restore_run(docker, &old.id, previous);
        let _ = discard(docker, new_id);
        return Err(error);
    }
    Ok(previous)
}

/// Puts the parked container back on `name` after the replacement's read-back failed, and removes the replacement.
/// The parked container keeps its id and writable layer, and is started again when it was running.
fn restore_backup(docker: &NodeSystem, name: &str, backup: &Backup) {
    let _ = discard(docker, &backup.replacement);
    let _ = rename(docker, &backup.id, name);
    restore_run(docker, &backup.id, backup.previous);
}

fn move_state(docker: &NodeSystem, want: &Want<'_>, found: &Spec) -> Result<(), Failure> {
    let when_stopped = if found.auto_remove {
        WhenStopped::Removed
    } else {
        WhenStopped::Kept
    };
    refuse_auto_remove(want.name, when_stopped)?;
    let url = match (want.state, found.status.as_str()) {
        (Converge::Running, "exited" | "created") => format!("/containers/{}/start", found.id),
        // A crash-looping container is stopped and started again: Docker answers a plain start 304.
        (Converge::Running, "restarting") => format!("/containers/{}/restart", found.id),
        (Converge::Running, "paused") => format!("/containers/{}/unpause", found.id),
        (Converge::Stopped, "running" | "restarting" | "paused") => {
            format!("/containers/{}/stop", found.id)
        }
        (_, status) => return Err(unsupported(want.name, status)),
    };
    post(docker, &url)
}

fn make(docker: &NodeSystem, want: &Want<'_>) -> Result<(), Failure> {
    let id = create_only(docker, want, want.name)?;
    if want.state == Converge::Running {
        post(docker, &format!("/containers/{id}/start"))?;
    }
    Ok(())
}

fn create_only(docker: &NodeSystem, want: &Want<'_>, name: &str) -> Result<String, Failure> {
    let url = format!("/containers/create?name={}", encode(name));
    let bytes = serde_json::to_vec(&spec_body(want)).map_err(|_| {
        Failure::new(
            API_FAILED,
            format!("{url}: the request could not be encoded"),
        )
    })?;
    match docker.request_json("POST", &url, &bytes)? {
        Answer { status: 201, body } => body
            .get("Id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: HTTP 201 with no Id"))),
        Answer { status, .. } => Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}"))),
    }
}

/// Destinations declared by `Config.Volumes` of one image reference.
fn image_volumes(docker: &NodeSystem, reference: &str) -> Result<BTreeSet<String>, Failure> {
    let url = format!("/images/{}/json", encode(reference));
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => {
            return Err(Failure::new(
                API_FAILED,
                format!("{reference} is not local"),
            ))
        }
        _ => return Err(unexpected(&url, &answer)),
    }
    Ok(answer
        .body
        .pointer("/Config/Volumes")
        .and_then(Value::as_object)
        .map(|paths| {
            paths
                .keys()
                .filter(|path| !path.is_empty())
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

fn spec_body(want: &Want<'_>) -> Value {
    let mounts: Vec<Value> = want
        .mounts
        .iter()
        .map(|mount| {
            json!({
                "Type": match mount.kind { MountKind::Bind => "bind", MountKind::Volume => "volume" },
                "Source": mount.source,
                "Target": mount.target,
                "ReadOnly": mount.read_only,
            })
        })
        .collect();
    let mut spec = json!({"Image": want.image, "HostConfig": {"Mounts": mounts}});
    if let Some(env) = want.env {
        spec["Env"] = json!(env);
    }
    if let Some(ports) = want.ports {
        let mut exposed = serde_json::Map::new();
        let mut bindings = serde_json::Map::new();
        for (ip, host_port, container_port) in ports {
            let key = format!("{container_port}/tcp");
            exposed.insert(key.clone(), json!({}));
            let entry = bindings.entry(key).or_insert_with(|| json!([]));
            if let Some(list) = entry.as_array_mut() {
                list.push(json!({"HostIp": ip, "HostPort": host_port.to_string()}));
            }
        }
        spec["ExposedPorts"] = Value::Object(exposed);
        spec["HostConfig"]["PortBindings"] = Value::Object(bindings);
    }
    if let Some(policy) = want.restart {
        spec["HostConfig"]["RestartPolicy"] = json!({"Name": policy});
    }
    if let Some(labels) = want.labels {
        spec["Labels"] = json!(labels);
    }
    if let Some(command) = want.command {
        spec["Cmd"] = json!(command);
    }
    if let Some(working_dir) = want.working_dir {
        spec["WorkingDir"] = json!(working_dir);
    }
    spec
}

fn confirm(docker: &NodeSystem, want: &Want<'_>) -> Result<(), Failure> {
    let Some(found) = read_spec(docker, want.name)? else {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} is missing", want.name),
        ));
    };
    if let Some(why) = drift(&found, want) {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{}: {why}", want.name),
        ));
    }
    if !status_ok(&found.status, want.state) {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} is {}", want.name, found.status),
        ));
    }
    Ok(())
}

fn read_spec(docker: &NodeSystem, name: &str) -> Result<Option<Spec>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        404 => return Ok(None),
        200 => {}
        _ => return Err(unexpected(&url, &answer)),
    }
    let reported = answer
        .body
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if reported != format!("/{name}") {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: Name is not /{name}"),
        ));
    }
    let id = answer
        .body
        .get("Id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no Id")))?
        .to_owned();
    let status = answer
        .body
        .pointer("/State/Status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if status.is_empty() {
        return Err(Failure::new(API_FAILED, format!("{url}: no State.Status")));
    }
    let auto_remove = answer
        .body
        .pointer("/HostConfig/AutoRemove")
        .and_then(Value::as_bool)
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no HostConfig.AutoRemove")))?;
    let image = answer
        .body
        .get("Image")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let config_image = answer
        .body
        .pointer("/Config/Image")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mounts = mounts_of(&answer.body)?;
    let env = answer
        .body
        .pointer("/Config/Env")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let ports = ports_of(&answer.body);
    let labels = answer
        .body
        .pointer("/Config/Labels")
        .and_then(Value::as_object)
        .map(|labels| {
            labels
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    let restart = answer
        .body
        .pointer("/HostConfig/RestartPolicy/Name")
        .and_then(Value::as_str)
        .unwrap_or("no")
        .to_owned();
    let command = answer
        .body
        .pointer("/Config/Cmd")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let working_dir = answer
        .body
        .pointer("/Config/WorkingDir")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Ok(Some(Spec {
        id,
        status,
        auto_remove,
        image,
        config_image,
        mounts,
        env,
        ports,
        labels,
        command,
        working_dir,
        restart: if restart.is_empty() {
            "no".to_owned()
        } else {
            restart
        },
    }))
}

/// The TCP ports `HostConfig.PortBindings` publishes. An empty `HostPort` is a port Docker picks, never one an order names.
fn ports_of(body: &Value) -> BTreeSet<Port> {
    let mut out = BTreeSet::new();
    let Some(bindings) = body
        .pointer("/HostConfig/PortBindings")
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (key, list) in bindings {
        let Some(container_port) = key
            .strip_suffix("/tcp")
            .and_then(|port| port.parse::<u16>().ok())
        else {
            continue;
        };
        for binding in list.as_array().into_iter().flatten() {
            let ip = binding["HostIp"].as_str().unwrap_or("").to_owned();
            if let Some(host_port) = binding["HostPort"]
                .as_str()
                .and_then(|port| port.parse::<u16>().ok())
            {
                out.insert((ip, host_port, container_port));
            }
        }
    }
    out
}

fn mounts_of(body: &Value) -> Result<Vec<Mount>, Failure> {
    let Some(items) = body.get("Mounts").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    items.iter().map(one_mount).collect()
}

fn one_mount(value: &Value) -> Result<Mount, Failure> {
    let kind = match value.get("Type").and_then(Value::as_str) {
        Some("bind") => MountKind::Bind,
        Some("volume") => MountKind::Volume,
        _ => return Err(Failure::new(API_FAILED, "a mount of an unknown type")),
    };
    let target = value
        .get("Destination")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let source = match kind {
        MountKind::Volume => value
            .get("Name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(""),
        MountKind::Bind => value.get("Source").and_then(Value::as_str).unwrap_or(""),
    }
    .to_owned();
    let read_only = !value.get("RW").and_then(Value::as_bool).unwrap_or(true);
    if source.is_empty() || target.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            "a mount without a source or a target",
        ));
    }
    Ok(Mount {
        kind,
        source,
        target,
        read_only,
    })
}

fn checked_mounts(mounts: &[MountInput]) -> Result<Vec<Mount>, Failure> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let at = mount.target.as_str();
        if !path_ok(at) {
            return Err(mount_invalid(at, "target"));
        }
        if !seen.insert(at.to_owned()) {
            return Err(mount_invalid(at, "a duplicate target"));
        }
        match mount.kind {
            MountKind::Bind => {
                if !path_ok(&mount.source) || std::fs::symlink_metadata(&mount.source).is_err() {
                    return Err(mount_invalid(at, "source"));
                }
            }
            MountKind::Volume => {
                if !name_ok(&mount.source) {
                    return Err(mount_invalid(at, "source"));
                }
            }
        }
        out.push(Mount {
            kind: mount.kind,
            source: mount.source.clone(),
            target: mount.target.clone(),
            read_only: mount.read_only,
        });
    }
    Ok(out)
}

fn read_env(path: &str) -> Result<Vec<String>, Failure> {
    let fail = || Failure::new("docker.input_invalid", "env".to_owned());
    if !path_ok(path) {
        return Err(fail());
    }
    // One descriptor: a rotation that replaces the path after this open cannot change the bytes that are sent.
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(path)
        .map_err(|_| fail())?;
    let meta = file.metadata().map_err(|_| fail())?;
    if !meta.file_type().is_file() || meta.permissions().mode() & 0o777 != 0o600 {
        return Err(fail());
    }
    #[cfg(test)]
    after_env_validated(path);
    let text = std::io::read_to_string(file).map_err(|_| fail())?;
    if text.contains('\0') {
        return Err(fail());
    }
    let mut pairs = Vec::new();
    let mut keys = BTreeSet::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(fail());
        };
        if !key_ok(key) || !keys.insert(key.to_owned()) {
            return Err(fail());
        }
        pairs.push(format!("{key}={value}"));
    }
    Ok(pairs)
}

#[cfg(test)]
thread_local! {
    static ENV_ROTATION: std::cell::RefCell<Option<fn(&str)>> = const { std::cell::RefCell::new(None) };
    static ENV_ROTATED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `rotate` after the env file is open and its type and mode have been checked, before its bytes are read.
#[cfg(test)]
pub(crate) fn on_env_validated(rotate: fn(&str)) {
    ENV_ROTATED.with(|flag| flag.set(false));
    ENV_ROTATION.with(|slot| *slot.borrow_mut() = Some(rotate));
}

/// Whether [`on_env_validated`] ran during the last read.
#[cfg(test)]
pub(crate) fn env_was_rotated() -> bool {
    ENV_ROTATED.with(std::cell::Cell::get)
}

#[cfg(test)]
fn after_env_validated(path: &str) {
    let rotate = ENV_ROTATION.with(|slot| slot.borrow_mut().take());
    if let Some(rotate) = rotate {
        ENV_ROTATED.with(|flag| flag.set(true));
        rotate(path);
    }
}

fn key_ok(key: &str) -> bool {
    let mut bytes = key.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn post(docker: &NodeSystem, url: &str) -> Result<(), Failure> {
    match docker.request("POST", url)? {
        Answer {
            status: 204 | 304, ..
        } => Ok(()),
        other => Err(unexpected(url, &other)),
    }
}

fn unsupported(name: &str, status: &str) -> Failure {
    Failure::new(
        "docker.container_state_unsupported",
        format!("{name} is {status}"),
    )
}

fn mount_invalid(target: &str, reason: &str) -> Failure {
    Failure::new("docker.mount_invalid", format!("{target}: {reason}"))
}

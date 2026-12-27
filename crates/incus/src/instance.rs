//! `incus.instance.ensure`: one Incus instance, copied from a snapshot, running, stopped or absent.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::shift::Range;
use crate::Failure;

/// The socket of a system Incus, used when the input names none.
pub(crate) const DEFAULT_SOCKET: &str = "/var/lib/incus/unix.socket";
/// Where Incus mounts each storage pool; a pool whose source is a disk image or block device is reached here.
pub(crate) const STORAGE_POOLS: &str = "/var/lib/incus/storage-pools";
/// The instance key that records the snapshot a copy came from, as `<project>/<instance>/<snapshot>`.
pub(crate) const SOURCE_KEY: &str = "user.source_snapshot";
/// The code for a root the walk could not shift back.
const UNSHIFT_FAILED: &str = "incus.idmap_unshift_failed";
/// The code for an unshift this executor cannot do: a root pool that is not btrfs, another Incus than the Node's own, or a
/// kernel without `openat2`.
const UNSHIFT_UNSUPPORTED: &str = "incus.idmap_unshift_unsupported";
/// The instance key the unshift writes before its first change: the copy's own `volatile.uuid`, so a key that a copy takes
/// over from its source names another instance and does not count.
pub(crate) const UNSHIFT_KEY: &str = "user.idmap_unshift_started";
/// The longest budget an order may give.
const MAX_SECONDS: u64 = 600;

/// An Incus project, instance, snapshot or profile name: no wildcard, no separator, nothing to escape in a URL.
static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]{0,62}$").expect("a valid pattern"));
/// An instance name as Incus admits it: a host name label.
static INSTANCE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9-]{0,62}$").expect("a valid pattern"));

/// Instance request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default, deserialize_with = "nullable")]
    pub socket: Socket,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: State,
    /// Source of the resource or traffic.
    #[serde(default)]
    pub source: Option<Source>,
    /// Profiles to assign to the instance.
    #[serde(default)]
    pub profiles: Option<Vec<String>>,
    /// Whether to copy the snapshot settings.
    #[serde(default)]
    pub inherit_snapshot_settings: bool,
    /// Whether to stop or remove the instance forcibly.
    #[serde(default)]
    pub force: bool,
    /// Deadline budget in seconds.
    pub timeout_seconds: u64,
    /// The Node folder under which `socket` is resolved, such as another Incus's instance root.
    #[serde(default, deserialize_with = "given")]
    pub socket_root: Option<String>,
    /// With `source`: instance keys set in the copy's create, and converged and read back on an existing copy.
    #[serde(default, deserialize_with = "map")]
    pub config: Option<BTreeMap<String, String>>,
    /// With `source`: whole devices set in the copy's create. Each replaces the snapshot's device of that name, so a copy
    /// never starts with its source's own NIC. An existing copy is left as it is.
    #[serde(default)]
    pub devices: Option<BTreeMap<String, BTreeMap<String, String>>>,
    /// The source whose recorded id map applies: a stopped copy's root is shifted back by it before its start.
    #[serde(default, deserialize_with = "given")]
    pub unshift: Option<Unshift>,
}

/// The instance whose ID map the copy still has on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unshift {
    /// Incus project name.
    pub project: String,
    /// Incus instance name.
    pub instance: String,
}

/// The desired lifecycle state of an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum State {
    /// Keep a running instance.
    Running,
    /// Keep a stopped instance.
    #[default]
    Stopped,
    /// Remove the instance.
    Absent,
}

/// The snapshot an instance is copied from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// Incus project name.
    pub project: String,
    /// Incus instance name.
    pub instance: String,
    /// Name of the source snapshot.
    pub snapshot: String,
}

impl Source {
    /// The exact source identity recorded on a snapshot copy.
    #[must_use]
    pub fn marker(&self) -> String {
        format!("{}/{}/{}", self.project, self.instance, self.snapshot)
    }
}

impl Input {
    /// Creates a stopped snapshot copy and returns its Incus UUID. Unlike `instance_ensure`,
    /// this never converges or stops a target that already exists, even from the same source.
    ///
    /// # Errors
    ///
    /// Fails if the copy request is invalid, Incus refuses the create or the copy cannot be identified.
    pub fn copy_new(&self) -> Result<String, Failure> {
        validate(self)?;
        let source = self
            .source
            .as_ref()
            .ok_or_else(|| invalid("missing source"))?;
        if self.state != State::Stopped {
            return Err(invalid("a new copy must be stopped"));
        }
        let incus = client(
            rooted_socket(&self.socket, self.socket_root.as_deref())?,
            self.socket_root.as_deref(),
            self.timeout_seconds,
        )?;
        // POST without refresh is exclusive. A change count from ensure cannot prove creation.
        copy(&incus, self, source)?;
        let url = format!("/1.0/instances/{}?project={}", self.name, self.project);
        read(&incus, &url)?
            .filter(|found| {
                found.status == "Stopped"
                    && found.source.as_deref() == Some(source.marker().as_str())
                    && self
                        .config
                        .as_ref()
                        .is_none_or(|config| holds(found, config))
            })
            .and_then(|mut found| found.config.remove("volatile.uuid"))
            .filter(|uuid| uuid::Uuid::try_parse(uuid).is_ok_and(|id| !id.is_nil()))
            .ok_or_else(|| {
                Failure::new(
                    "incus.readback_mismatch",
                    format!("{url} could not be verified after copy"),
                )
            })
    }

    /// A change to a named instance on the node's Incus daemon.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for an invalid target or time budget.
    pub fn new(
        project: &str,
        name: &str,
        timeout_seconds: u64,
        state: State,
    ) -> Result<Self, Failure> {
        validate_target(None, None, project, name, timeout_seconds)?;
        Ok(Self {
            project: project.into(),
            name: name.into(),
            state,
            timeout_seconds,
            ..Self::default()
        })
    }
}

impl From<Option<&str>> for Socket {
    fn from(socket: Option<&str>) -> Self {
        socket.map_or(Self::Omitted, |path| Self::Path(path.into()))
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
/// With `source`, a missing instance is first copied from that snapshot with the order's `profiles` or its snapshot's
/// profiles and isolation when `inherit_snapshot_settings` is requested. An existing one
/// must record that same snapshot. `absent` deletes exactly the named instance in the named project; a running one only with
/// `force`. Every background operation is awaited within `timeout_seconds`. With `unshift`, a stopped copy's root is
/// shifted back by the source's recorded id map before it starts ([`unshift`]).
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
/// `incus.operation_timeout` for one, or the walk of an `unshift`, that outlasts the budget; `incus.idmap_unshift_unsupported`
/// for an `unshift` with `socket` or `socket_root`, of a copy whose root pool is not btrfs, or on a kernel without `openat2`;
/// `incus.source_conflict` for an `unshift` of a copy whose `user.source_snapshot` names another instance;
/// `incus.idmap_unshift_failed` for a copy whose earlier walk began and did not end, a copy another walk claimed after this
/// one read it, a source, root disk or pool Incus lacks or answers unexpectedly, a recorded map that does not parse, or a
/// root the walk cannot open or shift, a mount point inside it included, and no unshift failure deletes anything;
/// `incus.readback_mismatch` when the instance does not read back as ordered.
pub fn instance_ensure(input: &Input) -> Result<u32, Failure> {
    validate(input)?;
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
            return Err(Failure::new(
                "incus.instance_volumes_attached",
                format!("{url} attaches {}", instance.volumes.join(", ")),
            ));
        }
        if instance.status != "Stopped" {
            if !input.force {
                return Err(Failure::new(
                    "incus.instance_running",
                    format!("{url} is {}", instance.status),
                ));
            }
            change(&incus, input, Change::Kill)?;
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
            Some(_) => Err(Failure::new(
                "incus.readback_mismatch",
                format!("{url} is still there"),
            )),
        };
    }

    match (&found, &input.source) {
        (None, None) => {
            return Err(Failure::new(
                "incus.instance_missing",
                format!("{url} is missing and the order names no source"),
            ));
        }
        (None, Some(source)) => {
            copy(&incus, input, source)?;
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

    let instance = found.ok_or_else(|| {
        Failure::new(
            "incus.readback_mismatch",
            format!("{url} is missing after its copy"),
        )
    })?;
    let status = instance.status.as_str();
    if input.state == State::Stopped
        && (status == "Running" || status == "Frozen" && input.force)
        && instance.ephemeral
    {
        return Err(Failure::new(
            "incus.instance_ephemeral",
            format!("{url} is ephemeral: stopping it would delete it"),
        ));
    }
    let action = match (input.state, status) {
        (State::Running, "Running") | (State::Stopped, "Stopped") => None,
        (State::Running, "Stopped") => Some(Change::Start),
        (State::Stopped, "Running") => Some(if input.force {
            Change::Kill
        } else {
            Change::Stop
        }),
        // A forced stop also stops a frozen instance, as `incus stop --force` does.
        (State::Stopped, "Frozen") if input.force => Some(Change::Kill),
        _ => {
            return Err(Failure::new(
                "incus.instance_state_unsupported",
                format!("{url} is {status}"),
            ));
        }
    };
    // Every refusal above reads only, so the configuration changes only once the order is known to proceed.
    if let Some(config) = input
        .config
        .as_ref()
        .filter(|config| !holds(&instance, config))
    {
        configure(&incus, &url, &instance, config)?;
        changes += 1;
    }
    // After the config, whose change carries the first read's ETag: the unshift reads the copy again to claim it.
    let start = Instant::now();
    if let (Some(Change::Start), Some(source)) = (action, &input.unshift) {
        changes += u32::from(unshift(&incus, input, &url, source)?);
    }
    let unshift_ms = start.elapsed().as_millis();
    if let Some(action) = action {
        change(&incus, input, action)?;
        if input.state == State::Running {
            tracing::info!(container = %input.name, unshift_ms, start_ms = start.elapsed().as_millis() - unshift_ms, "Incus boot");
        }
        changes += 1;
    }
    let want = if input.state == State::Running {
        "Running"
    } else {
        "Stopped"
    };
    match read(&incus, &url)? {
        Some(instance)
            if instance.status == want
                && input
                    .config
                    .as_ref()
                    .is_none_or(|config| holds(&instance, config)) =>
        {
            Ok(changes)
        }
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
fn configure(
    incus: &NodeSystem,
    url: &str,
    instance: &Found,
    config: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    let body = json!({"config": config});
    let (answer, _) = incus.send("PATCH", url, Some(&body), instance.etag.as_deref())?;
    settle(incus, answer, url)?;
    match read(incus, url)? {
        Some(instance) if holds(&instance, config) => Ok(()),
        _ => Err(Failure::new(
            "incus.readback_mismatch",
            format!("{url} does not read back the ordered config"),
        )),
    }
}

/// Whether `config` may set this instance key to this value. The keys form a closed list of resource limits, the boot flag
/// and the proxy environment, each with its value grammar. Every other key refuses: no `security.*`, `raw.*`, `linux.*`,
/// `user.*` or `volatile.*` key, since a privilege, an ID map, a raw LXC line or a kernel module would reach the host.
pub(crate) fn admitted(key: &str, value: &str) -> bool {
    match key {
        "limits.cpu" | "limits.processes" => count(value),
        "limits.memory" | "limits.memory.swap" => size(value),
        "boot.autostart" => matches!(value, "true" | "false"),
        // An isolated ID map only narrows what the container shares; a project that admits only isolated containers
        // checks it on the copy itself.
        "security.idmap.isolated" => value == "true",
        "environment.NO_PROXY" | "environment.no_proxy" => no_proxy(value),
        "environment.PATH" => search_path(value),
        // The PHP and Bun minors an Orbit Instance runs with, or `off`.
        "user.orbit.runtime.php" | "user.orbit.runtime.bun" => runtime_minor(value),
        _ => false,
    }
}

/// A search path: absolute folders separated by colons, without white space, control bytes or shell syntax.
pub(crate) fn search_path(value: &str) -> bool {
    value.len() <= 4096
        && value.split(':').all(|part| {
            part.starts_with('/')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"./-_+".contains(&byte))
        })
}

/// `off`, or a `major.minor` version of up to four digits each.
fn runtime_minor(value: &str) -> bool {
    value == "off"
        || value.split_once('.').is_some_and(|(major, minor)| {
            [major, minor].iter().all(|part| {
                (1..=4).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
}

/// A positive whole number without a leading zero, at most nine digits.
pub(crate) fn count(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 9
        && !value.starts_with('0')
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// A size: a positive whole number and a binary unit, such as `8GiB`.
fn size(value: &str) -> bool {
    ["KiB", "MiB", "GiB", "TiB"]
        .iter()
        .any(|unit| value.strip_suffix(unit).is_some_and(count))
}

/// A proxy exclusion list: names, addresses and CIDRs separated by commas, none empty, without white space or control bytes.
pub(crate) fn no_proxy(value: &str) -> bool {
    value.len() <= 4096
        && value.split(',').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b".:/-_*".contains(&byte))
        })
}

/// Whether the instance's own configuration holds every given key with its value.
fn holds(instance: &Found, config: &BTreeMap<String, String>) -> bool {
    config
        .iter()
        .all(|(key, value)| instance.config.get(key) == Some(value))
}

pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("incus.input_invalid", detail)
}

/// A field that may be omitted but, when given, must hold its type: `null` refuses, unlike an omitted field.
pub(crate) fn given<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

/// A string map that may be omitted but, when given, must be a map: `null` refuses, unlike an omitted field.
fn map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    BTreeMap::deserialize(deserializer).map(Some)
}

/// `socket` as the order gives it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Socket {
    /// Use the default socket.
    #[default]
    Omitted,
    /// An explicitly empty socket in a fixture.
    Null,
    /// A named daemon socket.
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
        socket.map_or_else(default_socket, std::path::PathBuf::from),
        Instant::now() + Duration::from_secs(timeout_seconds),
    );
    match socket_root {
        None => Ok(incus),
        Some(root) => incus.in_root(&root_path(root)?),
    }
}

/// The Node's own Incus socket.
#[cfg(not(test))]
fn default_socket() -> std::path::PathBuf {
    DEFAULT_SOCKET.into()
}

#[cfg(test)]
thread_local! {
    /// A test's fake in place of the default socket, on the thread that sets it: an order without `socket` reaches it.
    pub(crate) static TEST_DEFAULT_SOCKET: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The folder Incus mounts its storage pools in.
#[cfg(not(test))]
fn storage_pools() -> String {
    STORAGE_POOLS.to_owned()
}

#[cfg(test)]
thread_local! {
    /// A test's scratch folder in place of Incus's storage-pool mounts, on the thread that sets it.
    pub(crate) static TEST_STORAGE_POOLS: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn storage_pools() -> String {
    TEST_STORAGE_POOLS
        .with(|pools| pools.borrow().clone())
        .unwrap_or_else(|| STORAGE_POOLS.to_owned())
}

/// The folder that holds a Btrfs pool's `containers`: its `source` when that is a folder, or Incus's mount of the pool
/// when the source is a disk image or block device (a file-backed pool). Any other source fails; a missing one is left
/// for the open of the root to report.
pub(crate) fn pool_folder(name: &str, source: &str) -> Result<String, Failure> {
    use std::os::unix::fs::FileTypeExt;
    let failed = |detail: String| Failure::new(UNSHIFT_FAILED, detail);
    let kind = match std::fs::symlink_metadata(source) {
        Ok(metadata) => metadata.file_type(),
        Err(_) => return Ok(source.to_owned()),
    };
    if kind.is_dir() {
        return Ok(source.to_owned());
    }
    if !(kind.is_file() || kind.is_block_device()) {
        return Err(failed(format!(
            "pool {name} source {source} is neither a folder, a disk image nor a block device"
        )));
    }
    let mounted = format!("{}/{name}", storage_pools().trim_end_matches('/'));
    match std::fs::symlink_metadata(&mounted) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(mounted),
        _ => Err(failed(format!(
            "pool {name} is backed by {source}, and its mount {mounted} is not a folder"
        ))),
    }
}

#[cfg(test)]
fn default_socket() -> std::path::PathBuf {
    TEST_DEFAULT_SOCKET
        .with(|socket| socket.borrow().clone())
        .unwrap_or_else(|| DEFAULT_SOCKET.to_owned())
        .into()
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
            return Err(invalid(&format!(
                "config key {key:?} is not admitted, or its value does not match the key's grammar"
            )));
        }
    }
    if let Some(devices) = &input.devices {
        if input.source.is_none() {
            return Err(invalid("devices needs source"));
        }
        let plain_device = |(name, config): (&String, &BTreeMap<String, String>)| {
            NAME.is_match(name)
                && config.get("type").is_some_and(|kind| !kind.is_empty())
                && config
                    .iter()
                    .all(|(key, value)| crate::NAME.is_match(key) && crate::plain(value))
        };
        if !devices.iter().all(plain_device) {
            return Err(invalid("devices"));
        }
    }
    if let Some(unshift) = &input.unshift {
        let copied = input.source.as_ref().is_none_or(|source| {
            source.project == unshift.project && source.instance == unshift.instance
        });
        if input.state != State::Running
            || !NAME.is_match(&unshift.project)
            || !INSTANCE.is_match(&unshift.instance)
            || !copied
        {
            return Err(invalid("unshift"));
        }
        if input.socket_root.is_some() || !matches!(input.socket, Socket::Omitted) {
            // The walk acts in the executor's own namespace, so it reaches only the Node's own Incus at its default socket.
            return Err(Failure::new(
                UNSHIFT_UNSUPPORTED,
                "unshift through socket or socket_root",
            ));
        }
    }
    match (
        &input.source,
        &input.profiles,
        input.inherit_snapshot_settings,
    ) {
        (None, None, false) => Ok(()),
        (Some(_), _, _) if input.state == State::Absent => Err(invalid("source with absent")),
        (Some(source), profiles, inherit)
            if NAME.is_match(&source.project)
                && INSTANCE.is_match(&source.instance)
                && NAME.is_match(&source.snapshot)
                && (inherit && profiles.is_none()
                    || !inherit && profiles.as_deref().is_some_and(valid_profiles)) =>
        {
            Ok(())
        }
        _ => Err(invalid("source and profiles")),
    }
}

/// An absolute path with no empty, `.` or `..` part and no NUL byte.
fn plain_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && path
            .split('/')
            .skip(1)
            .all(|part| !matches!(part, "" | "." | ".."))
}

/// The id map Incus recorded at the instance's last start, `[]` when it records none.
fn recorded_map(metadata: &Value) -> Result<Vec<Range>, Failure> {
    let text = metadata
        .pointer("/config/volatile.last_state.idmap")
        .and_then(Value::as_str)
        .unwrap_or("[]");
    serde_json::from_str(text).map_err(|error| {
        Failure::new(
            UNSHIFT_FAILED,
            format!("volatile.last_state.idmap: {error}"),
        )
    })
}

/// The metadata of one `GET`, or `None` on a 404.
fn metadata(incus: &NodeSystem, url: &str) -> Result<Option<Value>, Failure> {
    match incus.request("GET", url, None)? {
        Answer::Sync(metadata) => Ok(Some(metadata)),
        Answer::Error(404, _) => Ok(None),
        other => Err(unexpected(url, &other)),
    }
}

/// Shifts a stopped copy's root back when its source's files were shifted: Incus copies them as they are on disk but drops
/// the copy's record of the map, so its first start would shift them again from the wrong base. Answers whether it changed
/// the copy.
///
/// Nothing happens when the copy records a map or the source records none (a source on idmapped mounts). Before any change
/// the copy's `user.source_snapshot` must name the source, and an earlier walk on the copy must not have begun: a walk that
/// stopped cannot be resumed, so the flow deletes such a copy and copies again. The root is Incus's own layout under the
/// pool of the disk mounted at `/`, which must be btrfs: `<config.source>/containers/<project>_<name>/rootfs`, or
/// `<name>` alone in the `default` project; a file-backed pool (its source a disk image or block device) is read through
/// Incus's mount of it, `/var/lib/incus/storage-pools/<pool>`. The marker goes on the copy before the walk's first change, by a `PATCH` with
/// `If-Match` and the `ETag` of the read that found no marker and no map: when another walk claimed the copy since, Incus
/// answers 412 and nothing changes. The walk stops at a mount point inside the root before that entry changes.
///
/// Its limit: the walk acts in the executor's own mount namespace, on the Incus behind the default socket, so an order
/// with `socket` or `socket_root` refuses.
fn unshift(
    incus: &NodeSystem,
    input: &Input,
    url: &str,
    source: &Unshift,
) -> Result<bool, Failure> {
    let failed = |detail: String| Failure::new(UNSHIFT_FAILED, detail);
    let (copy, etag) = incus
        .get(url)?
        .ok_or_else(|| failed(format!("{url} is missing")))?;
    if !recorded_map(&copy)?.is_empty() {
        return Ok(false);
    }
    let config = |key: &str| {
        copy.pointer("/config")
            .and_then(|config| config.get(key))
            .and_then(Value::as_str)
    };
    let marker = config(SOURCE_KEY).unwrap_or_default();
    if marker
        .splitn(3, '/')
        .take(2)
        .ne([source.project.as_str(), source.instance.as_str()])
        || marker.split('/').count() != 3
    {
        return Err(Failure::new(
            "incus.source_conflict",
            format!(
                "{url} records {marker:?}, the unshift {}/{}",
                source.project, source.instance
            ),
        ));
    }
    let uuid = config("volatile.uuid")
        .filter(|uuid| !uuid.is_empty())
        .ok_or_else(|| failed(format!("{url} has no volatile.uuid")))?;
    if config(UNSHIFT_KEY) == Some(uuid) {
        return Err(failed(format!(
            "{url}: an earlier walk began and the copy records no map"
        )));
    }
    let origin = format!(
        "/1.0/instances/{}?project={}",
        source.instance, source.project
    );
    let ranges = recorded_map(
        &metadata(incus, &origin)?.ok_or_else(|| failed(format!("{origin} is missing")))?,
    )?;
    if ranges.is_empty() {
        return Ok(false);
    }
    let disks = copy
        .get("expanded_devices")
        .and_then(Value::as_object)
        .ok_or_else(|| failed(format!("{url} has no expanded devices")))?;
    let mut at_root = disks.values().filter(|device| {
        device.get("type").and_then(Value::as_str) == Some("disk")
            && device.get("path").and_then(Value::as_str) == Some("/")
    });
    let pool = match (
        at_root
            .next()
            .and_then(|device| device.get("pool"))
            .and_then(Value::as_str),
        at_root.next(),
    ) {
        (Some(pool), None) if crate::NAME.is_match(pool) => pool,
        _ => return Err(failed(format!("{url} has no one root disk on a pool"))),
    };
    let pool_name = pool;
    let pool_url = format!("/1.0/storage-pools/{pool}");
    let pool =
        metadata(incus, &pool_url)?.ok_or_else(|| failed(format!("{pool_url} is missing")))?;
    if pool.get("driver").and_then(Value::as_str) != Some("btrfs") {
        return Err(Failure::new(
            UNSHIFT_UNSUPPORTED,
            format!("{pool_url} is {:?}", pool.get("driver")),
        ));
    }
    let base = pool
        .pointer("/config/source")
        .and_then(Value::as_str)
        .filter(|base| plain_path(base))
        .ok_or_else(|| failed(format!("{pool_url} has no plain source")))?;
    let base = pool_folder(pool_name, base)?;
    let folder = if input.project == "default" {
        input.name.clone()
    } else {
        format!("{}_{}", input.project, input.name)
    };
    let rootfs = format!("{}/containers/{folder}/rootfs", base.trim_end_matches('/'));
    let root = crate::shift::open_root(&rootfs).map_err(|error| walk_failure(&rootfs, &error))?;
    let etag =
        etag.ok_or_else(|| failed(format!("{url} answered no ETag to claim the walk with")))?;
    let mark = json!({"config": {UNSHIFT_KEY: uuid}});
    match incus.send("PATCH", url, Some(&mark), Some(&etag))? {
        (Answer::Error(412, _), _) => {
            return Err(failed(format!(
                "{url} changed since its read: another walk claimed the copy"
            )));
        }
        (answer, _) => settle(incus, answer, url)?,
    }
    let started = Instant::now();
    walk(&root, &rootfs, &ranges, &mut || {
        Instant::now() >= incus.deadline()
    })?;
    tracing::info!(container = %input.name, walk_ms = started.elapsed().as_millis(), "Incus unshift");
    Ok(true)
}

/// Walks the copy's root until `expired`; see [`unshift`].
pub(crate) fn walk(
    root: &std::os::fd::OwnedFd,
    rootfs: &str,
    ranges: &[Range],
    expired: &mut dyn FnMut() -> bool,
) -> Result<bool, Failure> {
    crate::shift::back(root, ranges, expired).map_err(|error| walk_failure(rootfs, &error))
}

/// A failed open or walk of the root: the deadline is a timeout, no `openat2` is unsupported, and anything else fails.
pub(crate) fn walk_failure(rootfs: &str, error: &std::io::Error) -> Failure {
    let code = match error.kind() {
        std::io::ErrorKind::TimedOut => TIMEOUT,
        std::io::ErrorKind::Unsupported => UNSHIFT_UNSUPPORTED,
        _ => UNSHIFT_FAILED,
    };
    Failure::new(code, format!("{rootfs}: {error}"))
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
            let ephemeral = metadata
                .get("ephemeral")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let volumes = attached_volumes(&metadata);
            let config = metadata
                .get("config")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
                .collect();
            Ok(Some(Found {
                status: status.to_owned(),
                source,
                config,
                etag,
                ephemeral,
                volumes,
            }))
        }
        (Answer::Error(404, _), _) => Ok(None),
        (other, _) => Err(unexpected(url, &other)),
    }
}

/// Custom storage volumes that block deleting the instance: every custom volume attached directly
/// to the instance (`devices`), plus any profile-inherited custom volume marked `dependent: true`
/// (which Incus would delete alongside the instance). A non-dependent shared volume inherited from
/// a profile (such as a node-level package cache) stays intact on the host when an instance goes.
/// When `devices` is absent from the metadata, every custom volume in `expanded_devices` counts.
fn attached_volumes(metadata: &Value) -> Vec<String> {
    let custom_volume = |device: &Value| {
        if device.get("type").and_then(Value::as_str) != Some("disk") {
            return None;
        }
        let pool = device.get("pool").and_then(Value::as_str)?;
        let volume = device.get("source").and_then(Value::as_str)?;
        Some(format!("{pool}/{volume}"))
    };
    let own = metadata.get("devices").and_then(Value::as_object);
    let expanded = metadata.get("expanded_devices").and_then(Value::as_object);
    let mut volumes = Vec::new();
    if let Some(own) = own {
        for device in own.values() {
            if let Some(volume) = custom_volume(device) {
                volumes.push(volume);
            }
        }
        if let Some(expanded) = expanded {
            for (name, device) in expanded {
                if !own.contains_key(name)
                    && device.get("dependent").and_then(Value::as_str) == Some("true")
                {
                    if let Some(volume) = custom_volume(device) {
                        volumes.push(volume);
                    }
                }
            }
        }
    } else if let Some(expanded) = expanded {
        for device in expanded.values() {
            if let Some(volume) = custom_volume(device) {
                volumes.push(volume);
            }
        }
    }
    volumes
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
    let url = format!(
        "/1.0/instances/{}/state?project={}",
        input.name, input.project
    );
    if matches!(change, Change::Stop) {
        let remaining = incus
            .remaining()
            .ok_or_else(|| Failure::new(TIMEOUT, &url))?;
        // Keep part of the original order budget for the force request and final readback.
        let grace = remaining
            .saturating_sub((remaining / 2).min(Duration::from_secs(10)))
            .min(Duration::from_secs(32));
        let graceful = incus.until(Instant::now() + grace);
        let body = json!({"action": "stop", "force": false, "timeout": grace.as_secs().saturating_sub(1).clamp(1, 30)});
        if graceful
            .request("PUT", &url, Some(&body))
            .and_then(|answer| settle(&graceful, answer, &url))
            .is_ok()
        {
            return Ok(());
        }
        let instance_url = format!("/1.0/instances/{}?project={}", input.name, input.project);
        match read(incus, &instance_url)? {
            Some(instance) if instance.status == "Stopped" => return Ok(()),
            Some(instance)
                if !instance.ephemeral
                    && matches!(instance.status.as_str(), "Running" | "Stopping") =>
            {
                return change_state(incus, &url, Change::Kill);
            }
            _ => {
                return Err(Failure::new(
                    API_FAILED,
                    format!("{url}: graceful shutdown failed and force is unsafe"),
                ));
            }
        }
    }
    change_state(incus, &url, change)
}

fn change_state(incus: &NodeSystem, url: &str, change: Change) -> Result<(), Failure> {
    let (action, force) = match change {
        Change::Start => ("start", false),
        Change::Stop => ("stop", false),
        Change::Kill => ("stop", true),
    };
    let body = json!({"action": action, "force": force});
    settle(incus, incus.request("PUT", url, Some(&body))?, url)
}

/// Copies the source snapshot into the named instance, with the source instance's type.
fn copy(incus: &NodeSystem, input: &Input, source: &Source) -> Result<(), Failure> {
    let snapshot = format!(
        "/1.0/instances/{}/snapshots/{}?project={}",
        source.instance, source.snapshot, source.project
    );
    let saved = match incus.request("GET", &snapshot, None)? {
        Answer::Sync(metadata) => metadata,
        Answer::Error(404, _) => return Err(Failure::new("incus.source_missing", snapshot)),
        other => return Err(unexpected(&snapshot, &other)),
    };
    let origin = format!(
        "/1.0/instances/{}?project={}",
        source.instance, source.project
    );
    let metadata = match incus.request("GET", &origin, None)? {
        Answer::Sync(metadata) => metadata,
        other => return Err(unexpected(&origin, &other)),
    };
    let kind = metadata
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("container");
    let profiles = if input.inherit_snapshot_settings {
        serde_json::from_value::<Vec<String>>(saved["profiles"].clone())
            .ok()
            .filter(|profiles| valid_profiles(profiles))
            .ok_or_else(|| {
                Failure::new(
                    "incus.source_invalid",
                    "the snapshot gave no valid profiles",
                )
            })?
    } else {
        input
            .profiles
            .clone()
            .ok_or_else(|| invalid("source and profiles"))?
    };
    let url = format!("/1.0/instances?project={}", input.project);
    let mut config = input.config.clone().unwrap_or_default();
    if input.inherit_snapshot_settings
        && (saved["config"]["security.idmap.isolated"] == "true"
            || saved["expanded_config"]["security.idmap.isolated"] == "true")
    {
        // Incus evaluates project restrictions before it merges the saved configuration into the copy.
        config.insert("security.idmap.isolated".to_owned(), "true".to_owned());
    }
    config.insert(SOURCE_KEY.to_owned(), source.marker());
    let mut body = json!({
        "name": input.name,
        "type": kind,
        "profiles": profiles,
        "config": config,
        "source": {"type": "copy", "source": format!("{}/{}", source.instance, source.snapshot), "project": source.project},
    });
    if let Some(devices) = &input.devices {
        // Incus keeps the snapshot's devices the body does not name; one it names is replaced whole.
        body["devices"] = json!(devices);
    }
    settle(incus, incus.request("POST", &url, Some(&body))?, &url)
}

fn valid_profiles(profiles: &[String]) -> bool {
    !profiles.is_empty() && profiles.iter().all(|profile| NAME.is_match(profile))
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

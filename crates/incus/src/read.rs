//! `incus.instance.read`: the state, configuration and snapshots of one Incus instance, and with `expanded` its type, whether it
//! is ephemeral and its expanded disk devices. It changes nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{Answer, API_FAILED};
use crate::instance::{
    client, given, invalid, nullable, rooted_socket, unexpected, validate_target, Socket,
};
use crate::Failure;

/// Readiness parameters for the Incus client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "bool")]
#[non_exhaustive]
pub enum Readiness {
    /// Read immediately.
    #[default]
    Immediate,
    /// Wait for the Incus daemon first.
    Wait,
}

impl From<bool> for Readiness {
    fn from(wait: bool) -> Self {
        if wait {
            Self::Wait
        } else {
            Self::Immediate
        }
    }
}

/// Instance query parameters for the Incus client.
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
    /// Deadline budget in seconds.
    pub timeout_seconds: u64,
    /// Also answer the type, `ephemeral` and the expanded disk devices.
    #[serde(default)]
    pub expanded: bool,
    /// Also answer the expanded configuration and every expanded device.
    #[serde(default)]
    pub devices: bool,
    /// Also include the last recorded start time.
    #[serde(default)]
    pub last_used_at: bool,
    /// Also read global IPv4 addresses of the named guest interface from current Incus state.
    #[serde(default, deserialize_with = "given")]
    pub ipv4_interface: Option<String>,
    /// Wait, within `timeout_seconds`, until Incus answers `GET /internal/ready`, then read.
    #[serde(default)]
    pub ready: Readiness,
    /// The Node folder under which `socket` is resolved, such as another Incus's instance root.
    #[serde(default, deserialize_with = "given")]
    pub socket_root: Option<String>,
}

impl Input {
    /// A read of a named instance on the node's Incus daemon.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for an invalid target or time budget.
    pub fn new(project: &str, name: &str, timeout_seconds: u64) -> Result<Self, Failure> {
        validate_target(None, None, project, name, timeout_seconds)?;
        Ok(Self {
            project: project.into(),
            name: name.into(),
            timeout_seconds,
            ..Self::default()
        })
    }
}

/// What the read answers, as the receipt's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InstanceRead {
    /// Incus holds no such instance in the project.
    Absent,
    /// The instance as Incus holds it.
    Present {
        /// Incus's status, such as `Running`, `Stopped` or `Frozen`.
        status: String,
        /// The instance's own configuration, `user.*` and `volatile.*` keys included; not the keys its profiles add.
        config: BTreeMap<String, String>,
        /// Its snapshots in the order Incus lists them.
        snapshots: Vec<Snapshot>,
        /// With `last_used_at`: the recorded start time in Incus's RFC 3339 format.
        #[serde(skip_serializing_if = "Option::is_none")]
        last_used_at: Option<String>,
        /// With `ipv4_interface`: the currently observed global addresses on that interface.
        #[serde(skip_serializing_if = "Option::is_none")]
        ipv4_addresses: Option<Vec<std::net::Ipv4Addr>>,
        /// With `expanded` only: its type, whether it is ephemeral and its expanded disk devices.
        #[serde(flatten)]
        expanded: Option<Expanded>,
        /// With `devices` only: the expanded configuration and every expanded device.
        #[serde(flatten)]
        devices: Option<Box<Devices>>,
    },
}

/// What `devices` adds to a present instance: the configuration and devices as Incus applies them, its profiles' included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Devices {
    /// The expanded configuration, the profiles' keys under the instance's own.
    pub expanded_config: BTreeMap<String, String>,
    /// Every expanded device, of any type, by its key, each as its string map.
    pub expanded_devices: BTreeMap<String, BTreeMap<String, String>>,
}

/// What `expanded` adds to a present instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Expanded {
    /// Incus's type of the instance, such as `container` or `virtual-machine`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Whether stopping the instance deletes it.
    pub ephemeral: bool,
    /// Every disk device of the expanded devices, the instance's own and its profiles', sorted by key.
    pub disks: Vec<Disk>,
}

/// One disk device of the instance's expanded devices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Disk {
    /// The device key, such as `root`.
    pub key: String,
    /// The storage pool, or `None` for a disk without one, such as a host folder.
    pub pool: Option<String>,
    /// The disk's `source`: a custom volume's name on its pool, a host path, or `None`, as for a root disk.
    pub source: Option<String>,
    /// The path inside the instance, `/` for the root disk, or `None` for a disk without one.
    pub path: Option<String>,
    /// Whether the device is the instance's own or one of its profiles adds.
    pub origin: Origin,
}

/// Where a device of the expanded devices comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Origin {
    /// The instance's own devices hold the key, so this is its own, also when a profile names the same key.
    Instance,
    /// Only a profile holds the key.
    Profile,
}

/// One snapshot of the instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Snapshot {
    /// The snapshot's own name, without the instance's.
    pub name: String,
    /// When Incus took it, as Incus answers it (RFC 3339).
    pub created_at: String,
}

/// Reads one instance with `GET /1.0/instances/<name>?project=<project>`, then its snapshot list without recursion, then
/// each snapshot alone for its creation time. With `expanded`, the first answer also gives the type, `ephemeral` and the
/// expanded devices; it needs no further request. With `ready`, it first waits within the deadline until Incus answers
/// `GET /internal/ready`. With `socket_root`, the socket is resolved inside that folder. A recursive read would carry every snapshot's configuration at once, which
/// grows with the snapshot history far past what the answer needs; here each answer is one instance or one snapshot.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for an Incus error other than a missing
/// instance, an unreachable socket, a `socket_root` that is not a folder it can open, or an answer without the fields read;
/// `incus.operation_timeout` past the deadline, an Incus that is still not ready with `ready` included.
pub fn instance_read(input: &Input) -> Result<InstanceRead, Failure> {
    read(input, Inventory::WithSnapshots)
}

impl Input {
    /// Check the instance itself without fetching its snapshot history.
    ///
    /// # Errors
    /// As for [`instance_read`] on the requested instance. Only a missing instance returns false.
    pub fn exists(&self) -> Result<bool, Failure> {
        Ok(matches!(
            read(self, Inventory::InstanceOnly)?,
            InstanceRead::Present { .. }
        ))
    }
}

#[derive(Clone, Copy)]
enum Inventory {
    InstanceOnly,
    WithSnapshots,
}

fn read(input: &Input, inventory: Inventory) -> Result<InstanceRead, Failure> {
    if input.ipv4_interface.as_ref().is_some_and(|interface| {
        interface.is_empty()
            || interface.len() > 15
            || !interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }) {
        return Err(invalid(
            "ipv4_interface must name a single network interface",
        ));
    }
    let socket = rooted_socket(&input.socket, input.socket_root.as_deref())?;
    validate_target(
        socket,
        input.socket_root.as_deref(),
        &input.project,
        &input.name,
        input.timeout_seconds,
    )?;
    let seconds = if input.devices {
        devices_budget(input.timeout_seconds)
    } else {
        input.timeout_seconds
    };
    let incus = client(socket, input.socket_root.as_deref(), seconds)?;
    if input.ready == Readiness::Wait {
        incus.wait_ready()?;
    }
    let url = format!("/1.0/instances/{}?project={}", input.name, input.project);
    let metadata = match incus.request("GET", &url, None)? {
        Answer::Sync(metadata) => metadata,
        Answer::Error(404, _) => return Ok(InstanceRead::Absent),
        other => return Err(unexpected(&url, &other)),
    };
    let malformed = |url: &str, what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if metadata.get("name").and_then(Value::as_str) != Some(input.name.as_str()) {
        return Err(malformed(&url, "another instance's name"));
    }
    let status = metadata
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed(&url, "no status"))?;
    let config = metadata
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed(&url, "no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed(&url, "a config value that is not a string"))?;
    let expanded = if input.expanded {
        Some(expanded(&metadata).ok_or_else(|| malformed(&url, "no type, ephemeral or devices"))?)
    } else {
        None
    };
    let devices = if input.devices {
        Some(Box::new(devices(&metadata).ok_or_else(|| {
            malformed(&url, "no expanded config or devices of strings")
        })?))
    } else {
        None
    };

    let ipv4_addresses = if let Some(interface) = &input.ipv4_interface {
        let state = format!(
            "/1.0/instances/{}/state?project={}",
            input.name, input.project
        );
        match incus.request("GET", &state, None)? {
            Answer::Sync(value) => Some(
                global_ipv4(&value, interface)
                    .ok_or_else(|| malformed(&state, "invalid interface address data"))?,
            ),
            other => return Err(unexpected(&state, &other)),
        }
    } else {
        None
    };

    // The list answers one URL per snapshot, `/1.0/instances/<name>/snapshots/<snapshot>`, its name not escaped.
    let list = format!(
        "/1.0/instances/{}/snapshots?project={}",
        input.name, input.project
    );
    let prefix = format!("/1.0/instances/{}/snapshots/", input.name);
    let names = if matches!(inventory, Inventory::WithSnapshots) {
        snapshot_names(
            incus.request("GET", &list, None)?,
            &list,
            &prefix,
            &input.project,
        )?
    } else {
        Vec::new()
    };
    let mut snapshots = Vec::with_capacity(names.len());
    for name in names {
        // Incus unescapes the snapshot name in the path twice (its router, then the handler), so the name is encoded twice:
        // `seed%41` goes as `seed%252541`, which a single encoding would turn into `seedA`. The answer must name it back.
        let one = format!(
            "{prefix}{}?project={}",
            encode(&encode(&name)),
            input.project
        );
        let created_at = match incus.request("GET", &one, None)? {
            Answer::Sync(snapshot)
                if snapshot.get("name").and_then(Value::as_str) != Some(name.as_str()) =>
            {
                return Err(malformed(&one, "another snapshot's name"));
            }
            Answer::Sync(snapshot) => snapshot
                .get("created_at")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| malformed(&one, "no created_at"))?,
            other => return Err(unexpected(&one, &other)),
        };
        snapshots.push(Snapshot { name, created_at });
    }
    let last_used_at = if input.last_used_at {
        Some(
            metadata["last_used_at"]
                .as_str()
                .filter(|value| value.len() <= 40)
                .ok_or_else(|| malformed(&url, "no last_used_at"))?
                .to_owned(),
        )
    } else {
        None
    };
    Ok(InstanceRead::Present {
        status: status.to_owned(),
        config,
        snapshots,
        last_used_at,
        ipv4_addresses,
        expanded,
        devices,
    })
}

fn global_ipv4(value: &Value, interface: &str) -> Option<Vec<std::net::Ipv4Addr>> {
    let network = value["network"].as_object()?;
    let Some(interface) = network.get(interface) else {
        return Some(Vec::new());
    };
    let entries = interface["addresses"].as_array()?;
    entries
        .iter()
        .filter(|entry| entry["family"] == "inet" && entry["scope"] == "global")
        .map(|entry| entry["address"].as_str()?.parse().ok())
        .collect()
}

/// The type, `ephemeral` and the expanded disk devices of one instance answer, or `None` when one of them is missing or a disk
/// field is not a string.
fn expanded(metadata: &Value) -> Option<Expanded> {
    let kind = metadata.get("type")?.as_str()?.to_owned();
    let ephemeral = metadata.get("ephemeral")?.as_bool()?;
    let own = metadata.get("devices")?.as_object()?;
    let field = |device: &Value, name: &str| match device.get(name) {
        None => Some(None),
        Some(value) => value.as_str().map(|value| Some(value.to_owned())),
    };
    let mut disks = Vec::new();
    for (key, device) in metadata.get("expanded_devices")?.as_object()? {
        if device.get("type")?.as_str()? != "disk" {
            continue;
        }
        let origin = if own.contains_key(key) {
            Origin::Instance
        } else {
            Origin::Profile
        };
        disks.push(Disk {
            key: key.clone(),
            pool: field(device, "pool")?,
            source: field(device, "source")?,
            path: field(device, "path")?,
            origin,
        });
    }
    // Sorted by key, so the answer is the same whatever order Incus or the JSON map keeps.
    disks.sort_by(|left, right| left.key.cmp(&right.key));
    Some(Expanded {
        kind,
        ephemeral,
        disks,
    })
}

/// The longest a read with `devices` may take, in seconds: its one deadline covers every request of the read.
pub(crate) const DEVICES_SECONDS: u64 = 60;

/// The one deadline of a read with `devices`, in seconds: `timeout_seconds`, at most [`DEVICES_SECONDS`]. Without `devices`
/// the deadline is `timeout_seconds`, as it always was.
pub(crate) fn devices_budget(timeout_seconds: u64) -> u64 {
    timeout_seconds.min(DEVICES_SECONDS)
}

/// The expanded configuration and devices of one instance answer, or `None` when one is missing or holds a value that is not
/// a string.
fn devices(metadata: &Value) -> Option<Devices> {
    let strings = |map: &Value| -> Option<BTreeMap<String, String>> {
        map.as_object()?
            .iter()
            .map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
            .collect()
    };
    let expanded_config = strings(metadata.get("expanded_config")?)?;
    let expanded_devices = metadata
        .get("expanded_devices")?
        .as_object()?
        .iter()
        .map(|(key, device)| Some((key.clone(), strings(device)?)))
        .collect::<Option<BTreeMap<_, _>>>()?;
    Some(Devices {
        expanded_config,
        expanded_devices,
    })
}

pub(crate) fn snapshot_names(
    answer: Answer,
    path: &str,
    prefix: &str,
    project: &str,
) -> Result<Vec<String>, Failure> {
    match answer {
        Answer::Sync(Value::Array(urls)) => urls
            .iter()
            .map(|entry| snapshot_name(entry.as_str()?, prefix, project))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    format!("{path}: a snapshot URL outside the instance"),
                )
            }),
        Answer::Sync(Value::Null) => Ok(Vec::new()),
        other => Err(unexpected(path, &other)),
    }
}

/// The snapshot name in one URL of the list, exactly as Incus lists it: Incus does not escape it, so a `%` is a `%`. The URL must
/// be `<prefix><name>` followed by exactly `?project=<project>`, which Incus adds unless the project is `default`. A name is
/// refused only when it cannot be one path part: empty, `.`, `..`, or holding a `/`.
fn snapshot_name(url: &str, prefix: &str, project: &str) -> Option<String> {
    let rest = url.strip_prefix(prefix)?;
    let name = if project == "default" {
        rest
    } else {
        rest.strip_suffix(format!("?project={project}").as_str())?
    };
    (!matches!(name, "" | "." | "..") && !name.contains('/')).then(|| name.to_owned())
}

/// Percent-encodes a snapshot name as one path part: every byte but the unreserved ones.
pub(crate) fn encode(name: &str) -> String {
    name.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Reads the container's root disk usage in bytes directly from Incus instance state (`disk.root.usage`),
/// returning `Ok(None)` if the instance is absent or the storage backend reports no positive root usage.
///
/// # Errors
///
/// Returns `incus.input_invalid` for invalid target names or `incus.api_failed` if the Incus request fails.
pub fn root_disk_usage(
    socket: Option<&str>,
    project: &str,
    name: &str,
    timeout_seconds: u64,
) -> Result<Option<u64>, Failure> {
    validate_target(socket, None, project, name, timeout_seconds)?;
    let incus = client(socket, None, timeout_seconds)?;
    let path = format!("/1.0/instances/{name}/state?project={project}");
    match incus.request("GET", &path, None)? {
        Answer::Sync(value) => Ok(value
            .get("disk")
            .and_then(|d| d.get("root"))
            .and_then(|r| r.get("usage"))
            .and_then(Value::as_u64)
            .filter(|&bytes| bytes > 0)),
        Answer::Error(404, _) => Ok(None),
        other => Err(unexpected(&path, &other)),
    }
}

/// A JSON object whose values are all strings, as a sorted map; `None` for any other value.
pub(crate) fn string_map(value: &Value) -> Option<BTreeMap<String, String>> {
    value
        .as_object()?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect()
}

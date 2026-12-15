//! `incus.profile.ensure` and `incus.profile.read`: one profile in one project.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::instance::no_proxy;
use crate::read::string_map;
use crate::{connect, not_converged, plain, Failure, State, NAME};

/// What `incus.profile.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProfileRead {
    /// Incus holds no such profile. A missing project reads the same.
    /// A profile another project owns is an error.
    Absent,
    /// The profile as Incus holds it.
    Present {
        /// Its description.
        description: String,
        /// Its configuration, as a map of strings.
        config: BTreeMap<String, String>,
        /// Its devices, each a map of strings.
        devices: BTreeMap<String, BTreeMap<String, String>>,
        /// The URL of each resource that uses it.
        used_by: Vec<String>,
    },
}

/// Profile request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Omitted keeps the description Incus holds. Present and empty clears it.
    #[serde(default, deserialize_with = "crate::instance::given")]
    pub description: Option<String>,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Devices of the resource.
    #[serde(default)]
    pub devices: BTreeMap<String, BTreeMap<String, String>>,
    /// Absolute host paths a folder disk may mount. The Gateway sends them.
    #[serde(default)]
    pub host_sources: Vec<String>,
    /// Admitted configuration keys to remove from the profile if present.
    #[serde(default)]
    pub remove_config: Vec<String>,
    /// Device names to remove from the profile if present.
    #[serde(default)]
    pub remove_devices: Vec<String>,
}

/// Profile query parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Merge one profile's description and admitted keys, or remove the profile when nothing uses it.
///
/// Present reads the profile and merges the given description, configuration keys and device properties into that
/// document, under the `ETag` of that read. A key, device property or description the order omits stays, except a
/// host folder mount: the profile's folder disks are exactly the ones the order names, so one the order no longer
/// names goes. An empty description clears the one Incus holds. The read-back refuses a profile whose name or project differs. A repeat
/// answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.project_missing`, `incus.project_profiles_not_owned`, `incus.profile_in_use`,
/// `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn profile_ensure(input: &EnsureInput) -> Result<u32, Failure> {
    if !wanted(input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "present takes a closed configuration, devices and host sources; absent takes none",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/profiles/{}?project={}", input.name, input.project);
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, &input.project, &input.name, found),
        State::Present => apply(&client, &path, input, found),
    }
}

/// Read one profile. It never writes.
///
/// The profile's `name` and `project` must be the ones named.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.operation_timeout` or `incus.api_failed`.
pub fn profile_read(input: &ReadInput) -> Result<ProfileRead, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/profiles/{}?project={}", input.name, input.project);
    let Some((profile, _)) = client.get(&path)? else {
        return Ok(ProfileRead::Absent);
    };
    present(&profile, &input.name, &input.project, &path)
}

fn wanted(input: &EnsureInput) -> bool {
    match input.state {
        State::Present => {
            input
                .description
                .as_deref()
                .is_none_or(|text| text.is_empty() || plain(text))
                && config_ok(&input.config)
                && remove_config_ok(&input.remove_config, &input.config)
                && sources_ok(&input.host_sources)
                && devices_ok(&input.devices, &input.host_sources)
                && remove_devices_ok(&input.remove_devices, &input.devices)
        }
        State::Absent => {
            input.description.as_deref().unwrap_or("").is_empty()
                && input.config.is_empty()
                && input.devices.is_empty()
                && input.host_sources.is_empty()
                && input.remove_config.is_empty()
                && input.remove_devices.is_empty()
        }
    }
}

fn config_ok(config: &BTreeMap<String, String>) -> bool {
    config.iter().all(|(key, value)| match key.as_str() {
        "environment.PATH" => path_env(value),
        "environment.VP_HOME"
        | "environment.COMPOSER_CACHE_DIR"
        | "environment.NPM_CONFIG_CACHE"
        | "environment.BUN_INSTALL_CACHE_DIR"
        | "environment.pnpm_config_store_dir" => absolute(value),
        "environment.VP_NO_UPDATE_CHECK" | "environment.NODE_USE_ENV_PROXY" => value == "1",
        "environment.HTTP_PROXY"
        | "environment.HTTPS_PROXY"
        | "environment.http_proxy"
        | "environment.https_proxy" => proxy(value),
        "environment.NO_PROXY" | "environment.no_proxy" => no_proxy(value),
        "security.privileged" | "security.nesting" => value == "false",
        "user.orbit.ci-scaleset-owner" => value == "orbit-ci-scaleset",
        _ => false,
    })
}

fn remove_config_ok(remove: &[String], set: &BTreeMap<String, String>) -> bool {
    remove.iter().all(|key| {
        !set.contains_key(key)
            && matches!(
                key.as_str(),
                "environment.PATH"
                    | "environment.VP_HOME"
                    | "environment.COMPOSER_CACHE_DIR"
                    | "environment.NPM_CONFIG_CACHE"
                    | "environment.BUN_INSTALL_CACHE_DIR"
                    | "environment.pnpm_config_store_dir"
                    | "environment.VP_NO_UPDATE_CHECK"
                    | "environment.NODE_USE_ENV_PROXY"
                    | "environment.HTTP_PROXY"
                    | "environment.HTTPS_PROXY"
                    | "environment.http_proxy"
                    | "environment.https_proxy"
                    | "environment.NO_PROXY"
                    | "environment.no_proxy"
                    | "security.privileged"
                    | "security.nesting"
                    | "user.orbit.ci-scaleset-owner"
            )
    })
}

fn remove_devices_ok(remove: &[String], set: &BTreeMap<String, BTreeMap<String, String>>) -> bool {
    remove
        .iter()
        .all(|name| NAME.is_match(name) && !set.contains_key(name))
}

fn path_env(value: &str) -> bool {
    !value.is_empty()
        && value
            .split(':')
            .all(|part| part == "$PATH" || absolute(part))
}

fn absolute(value: &str) -> bool {
    let mut parts = value.split('/');
    value.len() <= 4096
        && parts.next() == Some("")
        && parts.clone().all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|byte| byte.is_ascii_graphic())
        })
}

fn proxy(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    (1..=65535).contains(&port)
        && !host.is_empty()
        && host.len() <= 253
        && !host.contains("..")
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".:-[]".contains(&byte))
}

fn sources_ok(sources: &[String]) -> bool {
    sources
        .iter()
        .enumerate()
        .all(|(index, source)| absolute(source) && !sources[..index].contains(source))
}

/// A pool disk, a custom storage volume disk, a read-only folder disk whose source the order names, or a NIC on one
/// network, isolated from its other ports, with or without ACLs.
fn devices_ok(devices: &BTreeMap<String, BTreeMap<String, String>>, sources: &[String]) -> bool {
    devices
        .iter()
        .all(|(name, device)| NAME.is_match(name) && device_shape(name, device, sources))
}

fn device_shape(name: &str, device: &BTreeMap<String, String>, sources: &[String]) -> bool {
    match device.get("type").map(String::as_str) {
        Some("disk") if device.contains_key("pool") && device.contains_key("source") => {
            volume_disk(device)
        }
        Some("disk") if device.contains_key("source") => folder_disk(device, sources),
        Some("disk") => pool_disk(device),
        Some("nic") => nic(name, device),
        _ => false,
    }
}

fn volume_disk(device: &BTreeMap<String, String>) -> bool {
    device.len() == 4
        && device.get("type").map(String::as_str) == Some("disk")
        && device.get("pool").is_some_and(|pool| NAME.is_match(pool))
        && device
            .get("source")
            .is_some_and(|source| NAME.is_match(source))
        && device
            .get("path")
            .is_some_and(|path| path != "/" && absolute(path))
}

fn pool_disk(device: &BTreeMap<String, String>) -> bool {
    device.len() == 3
        && device.get("type").map(String::as_str) == Some("disk")
        && device.get("pool").is_some_and(|pool| NAME.is_match(pool))
        && device
            .get("path")
            .is_some_and(|path| path == "/" || absolute(path))
}

fn folder_disk(device: &BTreeMap<String, String>, sources: &[String]) -> bool {
    device.len() == 5
        && device.get("readonly").map(String::as_str) == Some("true")
        && matches!(
            device.get("shift").map(String::as_str),
            Some("true" | "false")
        )
        && device.get("source").is_some_and(|source| {
            device.get("path").is_some_and(|path| path == source)
                && sources.iter().any(|approved| approved == source)
        })
}

fn nic(name: &str, device: &BTreeMap<String, String>) -> bool {
    const ALLOWED: [&str; 9] = [
        "type",
        "name",
        "network",
        "security.acls",
        "security.port_isolation",
        "security.ipv4_filtering",
        "security.mac_filtering",
        "security.acls.default.egress.action",
        "security.acls.default.ingress.action",
    ];
    device.keys().all(|key| ALLOWED.contains(&key.as_str()))
        && device.get("name").map(String::as_str) == Some(name)
        && device
            .get("network")
            .is_some_and(|network| NAME.is_match(network))
        && device
            .get("security.acls")
            .is_none_or(|list| !list.is_empty() && list.split(',').all(|item| NAME.is_match(item)))
        && device
            .get("security.port_isolation")
            .is_none_or(|value| value == "true")
        && device
            .get("security.ipv4_filtering")
            .is_none_or(|value| value == "true")
        && device
            .get("security.mac_filtering")
            .is_none_or(|value| value == "true")
        && device
            .get("security.acls.default.egress.action")
            .is_none_or(|value| value == "reject")
        && device
            .get("security.acls.default.ingress.action")
            .is_none_or(|value| value == "reject")
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    project: &str,
    name: &str,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((profile, _)) = found else {
        return Ok(0);
    };
    require_profiles(client, project)?;
    owned(&profile, name, project)?;
    if users(&profile)? {
        return Err(Failure::new(
            "incus.profile_in_use",
            format!("{name} is in use"),
        ));
    }
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(name)),
    }
}

fn apply(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let description = match found {
        None => {
            require_profiles(client, &input.project)?;
            let description = input.description.as_deref().unwrap_or("").to_owned();
            let body = json!({
                "name": input.name,
                "description": description,
                "config": input.config,
                "devices": input.devices,
            });
            client.change(
                "POST",
                &format!("/1.0/profiles?project={}", input.project),
                Some(&body),
                None,
            )?;
            description
        }
        Some((profile, etag)) => {
            require_profiles(client, &input.project)?;
            owned(&profile, &input.name, &input.project)?;
            if holds(&profile, input, input.description.as_deref()) {
                return Ok(0);
            }
            let description = written_description(&profile, input.description.as_deref())?;
            let body = merged(&profile, input, &description)?;
            client.change("PUT", path, Some(&body), etag.as_deref())?;
            description
        }
    };
    read_back(client, path, input, &description)
}

/// The profile after the write. Its name and project must be the ones named, as on the pre-write read.
fn read_back(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    description: &str,
) -> Result<u32, Failure> {
    let Some((profile, _)) = client.get(path)? else {
        return Err(not_converged(&input.name));
    };
    owned(&profile, &input.name, &input.project)?;
    if holds(&profile, input, Some(description)) {
        Ok(1)
    } else {
        Err(not_converged(&input.name))
    }
}

/// Refuses a project whose profiles Incus keeps in `default`.
fn require_profiles(client: &crate::NodeSystem, project: &str) -> Result<(), Failure> {
    let (found, _) = client
        .get(&format!("/1.0/projects/{project}"))?
        .ok_or_else(|| Failure::new("incus.project_missing", project.to_owned()))?;
    if found.get("name").and_then(Value::as_str) != Some(project) {
        return Err(Failure::new(
            "incus.api_failed",
            "the project answer names another project",
        ));
    }
    let flag = found
        .get("config")
        .and_then(|config| config.get("features.profiles"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = if incus_true(flag) { project } else { "default" };
    if owner == project {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.project_profiles_not_owned",
            format!("{project} uses the default project's profiles"),
        ))
    }
}

/// Whether Incus reads a project-feature value as on.
fn incus_true(value: &str) -> bool {
    value.eq_ignore_ascii_case("true")
        || value == "1"
        || value.eq_ignore_ascii_case("yes")
        || value.eq_ignore_ascii_case("on")
}

/// The profile from this read, with `description` and the order's admitted keys written over it.
fn merged(profile: &Value, input: &EnsureInput, description: &str) -> Result<Value, Failure> {
    let mut config = string_field(profile.get("config"))?;
    for key in &input.remove_config {
        config.remove(key);
    }
    for (key, value) in &input.config {
        config.insert(key.clone(), value.clone());
    }
    let mut devices = device_field(profile.get("devices"))?;
    devices.retain(|name, device| !stale_folder(name, device, input));
    for name in &input.remove_devices {
        devices.remove(name);
    }
    for (name, device) in &input.devices {
        let slot = devices.entry(name.clone()).or_default();
        for (key, value) in device {
            slot.insert(key.clone(), value.clone());
        }
    }
    Ok(json!({
        "description": description,
        "config": config,
        "devices": devices,
    }))
}

/// The description a `PUT` carries. A sent description, including empty, replaces the one Incus holds. An omitted
/// description is the one from this read, so the update does not clear it.
fn written_description(profile: &Value, given: Option<&str>) -> Result<String, Failure> {
    if let Some(text) = given {
        return Ok(text.to_owned());
    }
    match profile.get("description") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Failure::new(
            "incus.api_failed",
            "description is not a string",
        )),
    }
}

/// Whether the profile holds every value the order names. `description` is none when the order omits it, so any
/// current description already matches.
fn holds(profile: &Value, input: &EnsureInput, description: Option<&str>) -> bool {
    description.is_none_or(|wanted| {
        profile
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            == wanted
    }) && keys_hold(profile.get("config"), &input.config)
        && input
            .remove_config
            .iter()
            .all(|key| profile.get("config").and_then(|map| map.get(key)).is_none())
        && device_field(profile.get("devices")).is_ok_and(|devices| {
            !devices
                .iter()
                .any(|(name, device)| stale_folder(name, device, input))
                && input
                    .remove_devices
                    .iter()
                    .all(|name| !devices.contains_key(name))
        })
        && input.devices.iter().all(|(name, device)| {
            keys_hold(
                profile.get("devices").and_then(|devices| devices.get(name)),
                device,
            )
        })
}

/// A disk that mounts a host folder (an absolute `source`) under a name the order does not give.
fn stale_folder(name: &str, device: &BTreeMap<String, String>, input: &EnsureInput) -> bool {
    !input.devices.contains_key(name)
        && device.get("type").map(String::as_str) == Some("disk")
        && device
            .get("source")
            .is_some_and(|source| source.starts_with('/'))
}

fn keys_hold(current: Option<&Value>, wanted: &BTreeMap<String, String>) -> bool {
    wanted.iter().all(|(key, value)| {
        current.and_then(|map| map.get(key)).and_then(Value::as_str) == Some(value.as_str())
    })
}

fn string_field(value: Option<&Value>) -> Result<BTreeMap<String, String>, Failure> {
    match value {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(value) => string_map(value)
            .ok_or_else(|| Failure::new("incus.api_failed", "config is not a map of strings")),
    }
}

fn device_field(
    value: Option<&Value>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, Failure> {
    match value {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(value) => device_map(value)
            .ok_or_else(|| Failure::new("incus.api_failed", "devices is not a map of string maps")),
    }
}

fn owned(profile: &Value, name: &str, project: &str) -> Result<(), Failure> {
    if profile.get("name").and_then(Value::as_str) != Some(name) {
        return Err(Failure::new(
            "incus.api_failed",
            "the profile answer names another profile",
        ));
    }
    if profile.get("project").and_then(Value::as_str) != Some(project) {
        return Err(Failure::new(
            "incus.api_failed",
            "the profile belongs to another project",
        ));
    }
    Ok(())
}

fn users(profile: &Value) -> Result<bool, Failure> {
    match profile.get("used_by") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Array(users)) => Ok(!users.is_empty()),
        Some(_) => Err(Failure::new("incus.api_failed", "used_by is not a list")),
    }
}

fn present(profile: &Value, name: &str, project: &str, path: &str) -> Result<ProfileRead, Failure> {
    let malformed = |what: &str| Failure::new("incus.api_failed", format!("{path}: {what}"));
    owned(profile, name, project)?;
    let description = profile
        .get("description")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("no description"))?
        .to_owned();
    let config = string_map(
        profile
            .get("config")
            .ok_or_else(|| malformed("no config"))?,
    )
    .ok_or_else(|| malformed("a config value that is not a string"))?;
    let devices = device_map(
        profile
            .get("devices")
            .ok_or_else(|| malformed("no devices"))?,
    )
    .ok_or_else(|| malformed("a device value that is not a string"))?;
    let used_by = used_by(profile).ok_or_else(|| malformed("used_by is not a list of strings"))?;
    Ok(ProfileRead::Present {
        description,
        config,
        devices,
        used_by,
    })
}

fn device_map(value: &Value) -> Option<BTreeMap<String, BTreeMap<String, String>>> {
    value
        .as_object()?
        .iter()
        .map(|(name, device)| Some((name.clone(), string_map(device)?)))
        .collect()
}

fn used_by(profile: &Value) -> Option<Vec<String>> {
    match profile.get("used_by")? {
        Value::Null => Some(Vec::new()),
        Value::Array(users) => users
            .iter()
            .map(|user| user.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn device() -> Value {
        json!({
            "root": { "type": "disk", "path": "/", "pool": "default" },
            "eth0": { "type": "nic", "name": "eth0", "network": "br0", "security.acls": "proxy" }
        })
    }

    fn config() -> Value {
        json!({
            "environment.PATH": "/usr/bin:$PATH",
            "environment.VP_HOME": "/var/lib/runtime",
            "environment.VP_NO_UPDATE_CHECK": "1",
            "environment.HTTP_PROXY": "http://10.0.0.1:3128",
            "environment.NO_PROXY": "localhost,127.0.0.1"
        })
    }

    fn owns(fake: &Fake) {
        fake.insert(
            "/1.0/projects/proj",
            json!({"name": "proj", "config": {"features.profiles": "true"}}),
        );
    }

    fn ensure(socket: &str, state: &str, extra: &Value) -> Value {
        let mut body = json!({
            "socket": socket, "project": "proj", "name": "default", "state": state, "timeout_ms": 5000
        });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                body.insert(key.clone(), value.clone());
            }
        }
        body
    }

    #[test]
    fn a_missing_profile_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        owns(&fake);
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({ "description": "runtime", "config": config(), "devices": device() }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("create"), 1);
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "GET", "POST", "GET", "GET", "GET"]);
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["devices"]["eth0"]["network"], "br0");
    }

    #[test]
    fn an_isolated_nic_needs_no_acl_and_a_named_acl_must_be_a_name() {
        let fake = Fake::new();
        owns(&fake);
        let nic = |extra: Value| {
            let mut device = json!({ "type": "nic", "name": "eth0", "network": "br0", "security.port_isolation": "true" });
            if let (Some(device), Some(extra)) = (device.as_object_mut(), extra.as_object()) {
                device.extend(extra.clone());
            }
            ensure(
                &fake.socket(),
                "present",
                &json!({ "devices": { "eth0": device } }),
            )
        };
        assert_eq!(
            incus_fixture!(
                profile_ensure,
                &nic(json!({
                    "security.ipv4_filtering": "true",
                    "security.mac_filtering": "true",
                }))
            ),
            Ok(1)
        );
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert!(doc["devices"]["eth0"].get("security.acls").is_none());
        assert_eq!(doc["devices"]["eth0"]["security.ipv4_filtering"], "true");
        assert_eq!(doc["devices"]["eth0"]["security.mac_filtering"], "true");
        for refused in [
            json!({"security.acls": ""}),
            json!({"security.acls": "a/b"}),
            json!({"security.port_isolation": "false"}),
            json!({"security.ipv4_filtering": "false"}),
            json!({"security.mac_filtering": "false"}),
        ] {
            assert_eq!(
                incus_fixture!(profile_ensure, &nic(refused.clone()))
                    .map_err(|failure| failure.code),
                Err("incus.input_invalid"),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_differing_device_is_replaced_and_a_repeat_only_reads() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "project": "proj", "description": "runtime", "config": config(), "devices": { "root": { "type": "disk", "path": "/", "pool": "old" } }, "used_by": [] }),
        );
        fake.insert(
            "/1.0/profiles/other?project=proj",
            json!({ "name": "other" }),
        );
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({ "description": "runtime", "config": config(), "devices": device() }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("put"), 1);
        assert_eq!(fake.calls()[2].method, "PUT");
        assert_eq!(fake.calls()[2].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.doc("/1.0/profiles/default?project=proj").expect("doc")["devices"]["root"]["pool"],
            "default"
        );
        assert_eq!(
            fake.doc("/1.0/profiles/other?project=proj").expect("other")["name"],
            "other"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn a_read_answers_the_profile_and_a_missing_one_stays_absent() {
        let fake = Fake::new();
        let socket = fake.socket();
        let read =
            json!({ "socket": socket, "project": "proj", "name": "default", "timeout_ms": 5000 });
        assert_eq!(
            incus_fixture!(profile_read, &read).expect("absent"),
            ProfileRead::Absent
        );
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "project": "proj", "description": "runtime", "config": config(), "devices": device(), "used_by": null }),
        );
        let present = incus_fixture!(profile_read, &read).expect("present");
        assert!(matches!(present, ProfileRead::Present { used_by, .. } if used_by.is_empty()));
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn a_bad_device_or_config_and_a_used_profile_write_nothing_new() {
        let fake = Fake::new();
        let socket = fake.socket();
        let bad = [
            json!({ "type": "usb" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "security.privileged": "true" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "raw.lxc": "x" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "dependent": "true" }),
        ];
        for device in bad {
            let body = ensure(
                &socket,
                "present",
                &json!({ "devices": { "root": device } }),
            );
            assert_eq!(
                incus_fixture!(profile_ensure, &body)
                    .expect_err("device")
                    .code,
                "incus.input_invalid"
            );
        }
        let body = ensure(
            &socket,
            "present",
            &json!({ "config": { "environment.PATH": "relative" } }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &body)
                .expect_err("path")
                .code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls(), Vec::new());
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "project": "proj", "description": "", "config": {}, "devices": {}, "used_by": ["/1.0/instances/app"] }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &ensure(&socket, "absent", &json!({})))
                .expect_err("used")
                .code,
            "incus.profile_in_use"
        );
        assert!(fake.doc("/1.0/profiles/default?project=proj").is_some());
    }

    #[test]
    fn an_answer_for_another_name_writes_nothing() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "other", "project": "proj", "description": "", "config": {}, "devices": {} }),
        );
        let socket = fake.socket();
        let error = incus_fixture!(profile_ensure, &ensure(
            &socket,
            "present",
            &json!({ "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } } }),
        ))
        .expect_err("name");
        assert_eq!(error.code, "incus.api_failed");
        assert_eq!(
            incus_fixture!(profile_read, &json!({ "socket": socket, "project": "proj", "name": "default", "timeout_ms": 5000 }))
                .expect_err("read")
                .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn an_unrelated_config_key_and_device_property_survive_the_merge() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({
                "name": "default",
                "project": "proj",
                "description": "runtime",
                "config": { "environment.PATH": "/bin:$PATH", "limits.memory": "2GiB" },
                "devices": {
                    "root": { "type": "disk", "path": "/", "pool": "old", "size": "20GiB" },
                    "eth1": { "type": "nic", "name": "eth1", "network": "other" }
                },
                "used_by": []
            }),
        );
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({
                "description": "runtime",
                "config": { "environment.PATH": "/usr/bin:$PATH" },
                "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } }
            }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("merge"), 1);
        let put = fake
            .calls()
            .into_iter()
            .find(|call| call.method == "PUT")
            .expect("one put");
        assert_eq!(put.if_match.as_deref(), Some("\"t1\""));
        assert_eq!(put.body["config"]["limits.memory"], "2GiB");
        assert_eq!(put.body["devices"]["root"]["size"], "20GiB");
        assert_eq!(put.body["devices"]["eth1"]["network"], "other");
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["config"]["limits.memory"], "2GiB");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["devices"]["root"]["pool"], "default");
        assert_eq!(doc["devices"]["root"]["size"], "20GiB");
        assert_eq!(doc["devices"]["eth1"]["network"], "other");
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    /// A folder mount the order no longer names goes; a device that mounts no host folder stays.
    #[test]
    fn a_folder_mount_the_order_drops_goes_and_other_devices_stay() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({
                "name": "default",
                "project": "proj",
                "description": "",
                "config": {},
                "devices": {
                    "root": { "type": "disk", "path": "/", "pool": "default" },
                    "runtime": { "type": "disk", "source": "/opt/old-runtime", "path": "/opt/old-runtime",
                        "readonly": "true" },
                    "eth1": { "type": "nic", "name": "eth1", "network": "other" }
                },
                "used_by": []
            }),
        );
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({
                "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } }
            }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("drop"), 1);
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert!(doc["devices"].get("runtime").is_none(), "{doc}");
        assert_eq!(doc["devices"]["eth1"]["network"], "other");
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
    }

    #[test]
    fn a_shared_profile_is_not_taken_for_the_projects_own() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/projects/proj",
            json!({"name": "proj", "config": {"features.profiles": "false"}}),
        );
        let shared = json!({
            "name": "default",
            "project": "default",
            "description": "host",
            "config": { "user.host": "keep" },
            "devices": { "root": { "type": "disk", "path": "/", "pool": "host" } },
            "used_by": []
        });
        fake.insert("/1.0/profiles/default?project=default", shared.clone());
        fake.insert("/1.0/profiles/default?project=proj", shared);
        let present = ensure(
            &socket,
            "present",
            &json!({
                "description": "runtime",
                "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } }
            }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &present)
                .expect_err("update")
                .code,
            "incus.project_profiles_not_owned"
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &ensure(&socket, "absent", &json!({})))
                .expect_err("delete")
                .code,
            "incus.project_profiles_not_owned"
        );
        assert_eq!(
            incus_fixture!(
                profile_ensure,
                &ensure(
                    &socket,
                    "present",
                    &json!({
                        "name": "other",
                        "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } }
                    }),
                )
            )
            .expect_err("create")
            .code,
            "incus.project_profiles_not_owned"
        );
        assert!(fake.doc("/1.0/profiles/other?project=proj").is_none());
        assert_eq!(
            fake.doc("/1.0/profiles/default?project=proj")
                .expect("view")["config"]["user.host"],
            "keep"
        );
        assert_eq!(
            fake.doc("/1.0/profiles/default?project=default")
                .expect("host")["devices"]["root"]["pool"],
            "host"
        );

        fake.insert(
            "/1.0/projects/proj",
            json!({"name": "proj", "config": {"features.profiles": "true"}}),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &present)
                .expect_err("owner")
                .code,
            "incus.api_failed"
        );
        assert_eq!(
            incus_fixture!(
                profile_read,
                &json!({
                    "socket": socket, "project": "proj", "name": "default", "timeout_ms": 5000
                })
            )
            .expect_err("read")
            .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        assert_eq!(
            fake.doc("/1.0/profiles/default?project=proj")
                .expect("view")["config"]["user.host"],
            "keep"
        );
    }

    #[test]
    fn the_default_project_owns_its_profiles_when_the_flag_is_off() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/default",
            json!({"name": "default", "config": {"features.profiles": "false"}}),
        );
        fake.insert(
            "/1.0/profiles/local?project=default",
            json!({
                "name": "local",
                "project": "default",
                "description": "",
                "config": { "limits.cpu": "2" },
                "devices": {},
                "used_by": []
            }),
        );
        let body = json!({
            "socket": fake.socket(),
            "project": "default",
            "name": "local",
            "state": "present",
            "timeout_ms": 5000,
            "config": { "environment.PATH": "/usr/bin:$PATH" }
        });
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("owned"), 1);
        let doc = fake
            .doc("/1.0/profiles/local?project=default")
            .expect("stored");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["config"]["limits.cpu"], "2");
    }

    #[test]
    fn a_config_only_update_keeps_a_nonempty_description() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({
                "name": "default",
                "project": "proj",
                "description": "kept by the host",
                "config": { "environment.PATH": "/bin:$PATH", "limits.memory": "2GiB" },
                "devices": { "root": { "type": "disk", "path": "/", "pool": "old", "size": "20GiB" } },
                "used_by": []
            }),
        );
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({ "config": { "environment.PATH": "/usr/bin:$PATH" } }),
        );
        assert!(body.get("description").is_none());
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("merge"), 1);
        let put = fake
            .calls()
            .into_iter()
            .find(|call| call.method == "PUT")
            .expect("one put");
        assert_eq!(put.body["description"], "kept by the host");
        assert_eq!(put.body["config"]["limits.memory"], "2GiB");
        assert_eq!(put.body["devices"]["root"]["size"], "20GiB");
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["description"], "kept by the host");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["config"]["limits.memory"], "2GiB");
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn an_explicit_empty_description_clears_a_nonempty_one() {
        let fake = Fake::new();
        owns(&fake);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({
                "name": "default",
                "project": "proj",
                "description": "kept by the host",
                "config": { "limits.memory": "2GiB" },
                "devices": { "root": { "type": "disk", "path": "/", "pool": "old", "size": "20GiB" } },
                "used_by": []
            }),
        );
        let body = ensure(&fake.socket(), "present", &json!({ "description": "" }));
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("clear"), 1);
        let put = fake
            .calls()
            .into_iter()
            .find(|call| call.method == "PUT")
            .expect("one put");
        assert_eq!(put.body["description"], "");
        assert_eq!(put.body["config"]["limits.memory"], "2GiB");
        assert_eq!(put.body["devices"]["root"]["size"], "20GiB");
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["description"], "");
        assert_eq!(doc["config"]["limits.memory"], "2GiB");
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn a_foreign_owner_on_the_final_read_is_refused() {
        let fake = Fake::new();
        owns(&fake);
        let target = "/1.0/profiles/default?project=proj";
        fake.insert(
            target,
            json!({
                "name": "default",
                "project": "proj",
                "description": "runtime",
                "config": { "environment.PATH": "/bin:$PATH" },
                "devices": {},
                "used_by": []
            }),
        );
        fake.answer_after_write(
            target,
            json!({
                "name": "default",
                "project": "default",
                "description": "runtime",
                "config": { "environment.PATH": "/usr/bin:$PATH" },
                "devices": {}
            }),
        );
        let error = incus_fixture!(
            profile_ensure,
            &ensure(
                &fake.socket(),
                "present",
                &json!({
                    "description": "runtime",
                    "config": { "environment.PATH": "/usr/bin:$PATH" }
                }),
            )
        )
        .expect_err("owner");
        assert_eq!(error.code, "incus.api_failed");
        assert_eq!(error.detail, "the profile belongs to another project");
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "GET", "PUT", "GET"]);
        let doc = fake.doc(target).expect("stored");
        assert_eq!(doc["project"], "proj");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["description"], "runtime");
    }

    fn folder(readonly: &str, source: &str, path: &str, shift: &str) -> Value {
        json!({
            "type": "disk",
            "source": source,
            "path": path,
            "readonly": readonly,
            "shift": shift
        })
    }

    #[test]
    fn a_read_only_folder_from_an_approved_source_is_created() {
        let fake = Fake::new();
        owns(&fake);
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({
                "host_sources": ["/srv/runtime", "/srv/agent"],
                "devices": {
                    "root": { "type": "disk", "path": "/", "pool": "default" },
                    "runtime": folder("true", "/srv/runtime", "/srv/runtime", "true"),
                    "agent": folder("true", "/srv/agent", "/srv/agent", "false")
                }
            }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("create"), 1);
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["devices"]["runtime"]["readonly"], "true");
        assert_eq!(doc["devices"]["runtime"]["source"], "/srv/runtime");
        assert_eq!(doc["devices"]["agent"]["shift"], "false");
        assert_eq!(doc["devices"]["root"]["pool"], "default");
        assert!(doc["devices"]["root"].get("source").is_none());
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("again"), 0);
    }

    #[test]
    fn an_out_of_scope_device_is_refused_before_any_request() {
        let fake = Fake::new();
        let socket = fake.socket();
        let sources = json!(["/srv/runtime", "/srv/agent"]);
        let cases = [
            (
                "root",
                json!({"type": "disk", "path": "/", "pool": "default", "size": "20GiB"}),
            ),
            (
                "root",
                json!({"type": "disk", "path": "/", "pool": "default", "source": "/srv/runtime", "readonly": "true", "shift": "true"}),
            ),
            (
                "share",
                folder("false", "/srv/runtime", "/srv/runtime", "true"),
            ),
            ("share", folder("true", "/tmp/other", "/tmp/other", "true")),
            (
                "share",
                folder("true", "/srv/runtime", "/srv/elsewhere", "true"),
            ),
            (
                "share",
                folder("true", "/srv/runtime", "/srv/runtime", "yes"),
            ),
            (
                "share",
                json!({"type": "disk", "source": "/srv/runtime", "path": "/srv/runtime", "shift": "true"}),
            ),
            (
                "eth0",
                json!({"type": "nic", "name": "eth0", "network": "br0", "security.acls": "proxy", "hwaddr": "aa:bb"}),
            ),
            (
                "eth0",
                json!({"type": "proxy", "listen": "tcp:127.0.0.1:1", "connect": "tcp:127.0.0.1:2", "nat": "true"}),
            ),
            ("eth0", json!({"type": "usb"})),
        ];
        for (name, device) in cases {
            let body = ensure(
                &socket,
                "present",
                &json!({ "host_sources": sources, "devices": { name: device } }),
            );
            assert_eq!(
                incus_fixture!(profile_ensure, &body)
                    .expect_err("device")
                    .code,
                "incus.input_invalid",
                "{name}"
            );
        }
        let relative = ensure(
            &socket,
            "present",
            &json!({
                "host_sources": ["relative"],
                "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } }
            }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &relative)
                .expect_err("source")
                .code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls(), Vec::new());
    }

    #[test]
    fn a_custom_volume_disk_and_package_cache_env_are_admitted_and_checked() {
        let fake = Fake::new();
        owns(&fake);
        let body = ensure(
            &fake.socket(),
            "present",
            &json!({
                "config": {
                    "environment.COMPOSER_CACHE_DIR": "/srv/orbit-cache/composer",
                    "environment.NPM_CONFIG_CACHE": "/srv/orbit-cache/npm",
                    "environment.BUN_INSTALL_CACHE_DIR": "/srv/orbit-cache/bun",
                    "environment.pnpm_config_store_dir": "/srv/orbit-cache/pnpm"
                },
                "devices": {
                    "root": { "type": "disk", "path": "/", "pool": "default" },
                    "pkg-cache": {
                        "type": "disk",
                        "pool": "orbit-instances",
                        "source": "orbit-pkg-cache",
                        "path": "/srv/orbit-cache"
                    }
                }
            }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("create"), 1);
        assert_eq!(incus_fixture!(profile_ensure, &body).expect("repeat"), 0);
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["devices"]["pkg-cache"]["source"], "orbit-pkg-cache");
        assert_eq!(doc["devices"]["pkg-cache"]["path"], "/srv/orbit-cache");
        assert_eq!(
            doc["config"]["environment.COMPOSER_CACHE_DIR"],
            "/srv/orbit-cache/composer"
        );
        assert_eq!(
            doc["config"]["environment.pnpm_config_store_dir"],
            "/srv/orbit-cache/pnpm"
        );

        let socket = fake.socket();
        // Legacy PNPM_STORE_DIR is rejected by the profile allowlist.
        let legacy_pnpm = ensure(
            &socket,
            "present",
            &json!({ "config": { "environment.PNPM_STORE_DIR": "/srv/orbit-cache/pnpm" } }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &legacy_pnpm)
                .expect_err("legacy pnpm env")
                .code,
            "incus.input_invalid"
        );
        // Removing cache env keys and pkg-cache device cleans them up idempotently.
        let strip = ensure(
            &socket,
            "present",
            &json!({
                "remove_config": [
                    "environment.COMPOSER_CACHE_DIR",
                    "environment.NPM_CONFIG_CACHE",
                    "environment.BUN_INSTALL_CACHE_DIR",
                    "environment.pnpm_config_store_dir"
                ],
                "remove_devices": ["pkg-cache"],
                "devices": {
                    "root": { "type": "disk", "path": "/", "pool": "default" }
                }
            }),
        );
        assert_eq!(incus_fixture!(profile_ensure, &strip).expect("strip"), 1);
        assert_eq!(
            incus_fixture!(profile_ensure, &strip).expect("repeat strip"),
            0
        );
        let stripped = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stripped");
        assert!(stripped["devices"].get("pkg-cache").is_none());
        assert!(stripped["config"]
            .get("environment.pnpm_config_store_dir")
            .is_none());
        assert!(stripped["config"]
            .get("environment.COMPOSER_CACHE_DIR")
            .is_none());
        for bad_device in [
            json!({"type": "disk", "pool": "orbit-instances", "source": "orbit-pkg-cache", "path": "/"}),
            json!({"type": "disk", "pool": "orbit-instances", "source": "/etc/passwd", "path": "/srv/orbit-cache"}),
            json!({"type": "disk", "pool": "orbit-instances", "source": "orbit-pkg-cache", "path": "relative"}),
            json!({"type": "disk", "pool": "orbit-instances", "source": "orbit-pkg-cache", "path": "/srv/orbit-cache", "dependent": "true"}),
        ] {
            let order = ensure(
                &socket,
                "present",
                &json!({ "devices": { "pkg-cache": bad_device } }),
            );
            assert_eq!(
                incus_fixture!(profile_ensure, &order)
                    .expect_err("bad volume disk")
                    .code,
                "incus.input_invalid"
            );
        }
        let bad_env = ensure(
            &socket,
            "present",
            &json!({ "config": { "environment.COMPOSER_CACHE_DIR": "relative/path" } }),
        );
        assert_eq!(
            incus_fixture!(profile_ensure, &bad_env)
                .expect_err("bad cache env")
                .code,
            "incus.input_invalid"
        );
    }
}

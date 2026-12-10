//! Create an empty custom filesystem volume or remove an unused one.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::read::encode;
use crate::NodeSystem as Client;
use crate::{connect, not_converged, plain, Failure, State, NAME};

const SOURCE_KEY: &str = "user.source";
const COPYING_KEY: &str = "user.source.copying";

/// Volume request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus storage pool name.
    pub pool: String,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// With `absent`: delete the volume with its snapshots and backups, as Incus's `DELETE` does.
    #[serde(default)]
    pub with_snapshots: bool,
}

/// Ensures an empty filesystem volume or removes an unused custom volume in its own project.
///
/// # Errors
///
/// Returns an error when the project does not own its storage, the resource conflicts, Incus refuses
/// the request, or the deadline expires.
pub fn volume_ensure(input: &Input) -> Result<u32, Failure> {
    if input.config.contains_key(SOURCE_KEY)
        || input.config.contains_key(COPYING_KEY)
        || input.config.keys().any(|key| key.starts_with("volatile."))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "config may not set user.source or a volatile key",
        ));
    }
    let path = format!(
        "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
        input.pool, input.name, input.project
    );
    match input.state {
        State::Absent if input.config.is_empty() => absent(input, &path),
        State::Present if !input.with_snapshots => empty(input, &path),
        _ => Err(Failure::new(
            "incus.input_invalid",
            "present takes config and absent takes with_snapshots",
        )),
    }
}

fn absent(input: &Input, path: &str) -> Result<u32, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.pool, &input.name],
    )?;
    owns_storage(&client, &input.project)?;
    let Some((volume, _)) = client.get(path)? else {
        return Ok(0);
    };
    refuse_unsupported(&volume, &input.name)?;
    if volume["config"].get(COPYING_KEY).is_some() && !client.copies(&input.project)?.is_empty() {
        return Err(Failure::new(
            "incus.copy_in_progress",
            format!("{} may still be being copied", input.name),
        ));
    }
    if volume["used_by"]
        .as_array()
        .is_none_or(|used| !used.is_empty())
    {
        return Err(Failure::new(
            "incus.volume_in_use",
            format!("{} is used by {}", input.name, volume["used_by"]),
        ));
    }
    // A DELETE also removes the volume's snapshots and backups, which are resources of their own: only `with_snapshots`
    // orders them gone with it.
    if !input.with_snapshots {
        for (kind, code) in [
            ("snapshots", "incus.volume_has_snapshots"),
            ("backups", "incus.volume_has_backups"),
        ] {
            let list = format!(
                "/1.0/storage-pools/{}/volumes/custom/{}/{kind}?project={}",
                input.pool, input.name, input.project
            );
            let (names, _) = client
                .get(&list)?
                .ok_or_else(|| not_converged(&input.name))?;
            if names.as_array().is_none_or(|names| !names.is_empty()) {
                return Err(Failure::new(
                    code,
                    format!("{} has {kind} {names}", input.name),
                ));
            }
        }
    }
    // The one DELETE follows the fresh read: Incus deletes no snapshot of a volume it refuses, and an attached volume refuses
    // above, so `with_snapshots` removes only what that read found free.
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(&input.name)),
    }
}

/// Refuses a project whose custom volumes Incus keeps in `default` (`features.storage.volumes` off), so every read and write
/// acts in the project the order names and never silently in another. The name is percent-encoded once, so a caller that
/// admits a `#` or a `:` still addresses that project.
pub(crate) fn owns_storage(client: &Client, project: &str) -> Result<(), Failure> {
    let (found, _) = client
        .get(&format!("/1.0/projects/{}", encode(project)))?
        .ok_or_else(|| Failure::new("incus.project_missing", project.to_owned()))?;
    if found["config"]["features.storage.volumes"] == "true" {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.project_storage_not_owned",
            format!("{project} keeps its volumes in default"),
        ))
    }
}

/// An empty filesystem volume with `config`. A volume of that name that records a source is a copy and refuses; an empty
/// one only converges its keys. Answers the number of changes, 0 on a repeat.
fn empty(input: &Input, path: &str) -> Result<u32, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.pool, &input.name],
    )?;
    if input
        .config
        .iter()
        .any(|(key, value)| !NAME.is_match(key) || !plain(value))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "a config key is not a plain key, or a value is empty or padded",
        ));
    }
    owns_storage(&client, &input.project)?;
    let mut changes = 0;
    let (found, etag) = if let Some(found) = client.get(path)? {
        found
    } else {
        let list = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            input.pool, input.project
        );
        let body = json!({"name": input.name, "type": "custom", "content_type": "filesystem", "config": input.config});
        client.change("POST", &list, Some(&body), None)?;
        changes += 1;
        client
            .get(path)?
            .ok_or_else(|| not_converged(&input.name))?
    };
    refuse_unsupported(&found, &input.name)?;
    if found["config"].get(SOURCE_KEY).is_some() || found["content_type"] != "filesystem" {
        return Err(Failure::new(
            "incus.volume_source_conflict",
            format!("{} is not an empty filesystem volume", input.name),
        ));
    }
    if input
        .config
        .iter()
        .all(|(key, value)| config_matches(key, &found["config"][key.as_str()], value))
    {
        return Ok(changes);
    }
    put(&client, path, &found, etag.as_deref(), &input.config)?;
    let (volume, _) = client
        .get(path)?
        .ok_or_else(|| not_converged(&input.name))?;
    if input
        .config
        .iter()
        .all(|(key, value)| config_matches(key, &volume["config"][key.as_str()], value))
    {
        Ok(changes + 1)
    } else {
        Err(not_converged(&input.name))
    }
}

/// Compares a volume config entry against `wanted`. For `size`, accepts normalized byte-size
/// representations (such as `20GiB`, `20480MiB`, `21474836480`, `21474836480B`) that denote the
/// exact same byte count so `volume_ensure` stays idempotent across Incus unit normalization.
fn config_matches(key: &str, actual: &Value, wanted: &str) -> bool {
    let Some(actual) = actual.as_str() else {
        return false;
    };
    if actual == wanted {
        return true;
    }
    if key == "size" {
        if let (Some(a), Some(w)) = (parse_size_bytes(actual), parse_size_bytes(wanted)) {
            return a == w;
        }
    }
    false
}

/// Parses an Incus byte-size string (whole positive integer with an optional binary or SI unit).
fn parse_size_bytes(value: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 13] = [
        ("KiB", 1024),
        ("MiB", 1024_u64.pow(2)),
        ("GiB", 1024_u64.pow(3)),
        ("TiB", 1024_u64.pow(4)),
        ("PiB", 1024_u64.pow(5)),
        ("kB", 1000),
        ("KB", 1000),
        ("MB", 1000_u64.pow(2)),
        ("GB", 1000_u64.pow(3)),
        ("TB", 1000_u64.pow(4)),
        ("PB", 1000_u64.pow(5)),
        ("B", 1),
        ("", 1),
    ];
    let trimmed = value.trim();
    for (suffix, multiplier) in UNITS {
        let Some(digits) = trimmed.strip_suffix(suffix) else {
            continue;
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return digits.parse::<u64>().ok()?.checked_mul(multiplier);
        }
    }
    None
}

fn put(
    client: &Client,
    path: &str,
    found: &Value,
    etag: Option<&str>,
    keys: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    let mut config = found["config"].as_object().cloned().unwrap_or_default();
    config.remove(COPYING_KEY);
    for (key, value) in keys {
        config.insert(key.clone(), json!(value));
    }
    let body =
        json!({"config": config, "description": found["description"].as_str().unwrap_or("")});
    client.change("PUT", path, Some(&body), etag)
}

/// Refuses a volume this primitive does not handle: an ISO volume, which Incus imports rather than copies.
fn refuse_unsupported(volume: &Value, name: &str) -> Result<(), Failure> {
    if volume["content_type"] == "iso" {
        return Err(Failure::new(
            "incus.volume_type_unsupported",
            format!("{name} is an ISO volume"),
        ));
    }
    Ok(())
}

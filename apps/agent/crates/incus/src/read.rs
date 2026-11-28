//! `incus.instance.read`: the state, configuration and snapshots of one Incus instance. It changes nothing.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{Answer, NodeSystem, API_FAILED};
use crate::instance::{invalid, unexpected, validate_target, DEFAULT_SOCKET};
use crate::Failure;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    name: String,
    timeout_seconds: u64,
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
    },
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
/// each snapshot alone for its creation time. A recursive read would carry every snapshot's configuration at once, which
/// grows with the snapshot history far past what the answer needs; here each answer is one instance or one snapshot.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for an Incus error other than a missing
/// instance, an unreachable socket or an answer without the fields read; `incus.operation_timeout` past the deadline.
pub fn instance_read(input: &Value) -> Result<InstanceRead, Failure> {
    let input: Input = serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    validate_target(input.socket.as_deref(), &input.project, &input.name, input.timeout_seconds)?;
    let incus = NodeSystem::new(
        input.socket.as_deref().unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(input.timeout_seconds),
    );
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
    let status = metadata.get("status").and_then(Value::as_str).ok_or_else(|| malformed(&url, "no status"))?;
    let config = metadata
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed(&url, "no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed(&url, "a config value that is not a string"))?;

    // The list answers one URL per snapshot, `/1.0/instances/<name>/snapshots/<snapshot>`, its name percent-encoded.
    let list = format!("/1.0/instances/{}/snapshots?project={}", input.name, input.project);
    let prefix = format!("/1.0/instances/{}/snapshots/", input.name);
    let names = match incus.request("GET", &list, None)? {
        Answer::Sync(Value::Array(urls)) => urls
            .iter()
            .map(|entry| snapshot_name(entry.as_str()?, &prefix, &input.project))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| malformed(&list, "a snapshot URL outside the instance"))?,
        Answer::Sync(Value::Null) => Vec::new(),
        other => return Err(unexpected(&list, &other)),
    };
    let mut snapshots = Vec::with_capacity(names.len());
    for name in names {
        let one = format!("{prefix}{}?project={}", encode(&name), input.project);
        let created_at = match incus.request("GET", &one, None)? {
            Answer::Sync(snapshot) => snapshot
                .get("created_at")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| malformed(&one, "no created_at"))?,
            other => return Err(unexpected(&one, &other)),
        };
        snapshots.push(Snapshot { name, created_at });
    }
    Ok(InstanceRead::Present { status: status.to_owned(), config, snapshots })
}

/// The snapshot name in one URL of the list, when the URL is a snapshot of the instance under `prefix` in `project`: any name
/// Incus admits, percent-decoded, but one path part. A URL of another instance or project, or one that does not decode, is
/// `None`. Incus names the project in the query unless it is `default`.
fn snapshot_name(url: &str, prefix: &str, project: &str) -> Option<String> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let named = query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("project="))
        .map(decode)
        .collect::<Option<Vec<_>>>()?;
    let same_project = match named.as_slice() {
        [] => project == "default",
        [named] => named == project,
        _ => false,
    };
    let name = decode(path.strip_prefix(prefix)?)?;
    (same_project && !matches!(name.as_str(), "" | "." | "..") && !name.contains('/') && !name.chars().any(char::is_control)).then_some(name)
}

/// Decodes `%XX` escapes; `None` for a broken escape or bytes that are not UTF-8.
fn decode(raw: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(raw.len());
    let mut rest = raw.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(byte);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

/// Percent-encodes a snapshot name as one path part: every byte but the unreserved ones.
fn encode(name: &str) -> String {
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

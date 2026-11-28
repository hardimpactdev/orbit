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

/// Reads one instance with `GET /1.0/instances/<name>?project=<project>&recursion=1`, one request, so the status, the
/// configuration and the snapshots come from the same moment.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for an Incus error other than a missing
/// instance, an unreachable socket or an answer without the fields read; `incus.operation_timeout` past the deadline.
pub fn instance_read(input: &Value) -> Result<InstanceRead, Failure> {
    let input: Input =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    validate_target(
        input.socket.as_deref(),
        &input.project,
        &input.name,
        input.timeout_seconds,
    )?;
    let incus = NodeSystem::new(
        input.socket.as_deref().unwrap_or(DEFAULT_SOCKET),
        Instant::now() + Duration::from_secs(input.timeout_seconds),
    );
    let url = format!(
        "/1.0/instances/{}?project={}&recursion=1",
        input.name, input.project
    );
    let metadata = match incus.request("GET", &url, None)? {
        Answer::Sync(metadata) => metadata,
        Answer::Error(404, _) => return Ok(InstanceRead::Absent),
        other => return Err(unexpected(&url, &other)),
    };
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if metadata.get("name").and_then(Value::as_str) != Some(input.name.as_str()) {
        return Err(malformed("another instance's name"));
    }
    let status = metadata
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("no status"))?;
    let config = metadata
        .get("config")
        .and_then(Value::as_object)
        .ok_or_else(|| malformed("no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed("a config value that is not a string"))?;
    // Incus answers `null` for an instance without snapshots.
    let snapshots = match metadata.get("snapshots") {
        None => {
            return Err(malformed(
                "no snapshots: the answer is not the full instance",
            ))
        }
        Some(Value::Null) => Vec::new(),
        Some(list) => list
            .as_array()
            .ok_or_else(|| malformed("snapshots that are not a list"))?
            .iter()
            .map(|snapshot| {
                let name = snapshot.get("name").and_then(Value::as_str)?;
                let created_at = snapshot.get("created_at").and_then(Value::as_str)?;
                Some(Snapshot {
                    name: name.to_owned(),
                    created_at: created_at.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| malformed("a snapshot without a name or created_at"))?,
    };
    Ok(InstanceRead::Present {
        status: status.to_owned(),
        config,
        snapshots,
    })
}

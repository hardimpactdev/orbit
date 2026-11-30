//! `incus.volume.read`: the state, description, configuration, users and snapshots of one storage volume. It changes nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::API_FAILED;
use crate::read::encode;
use crate::{connect, input, Failure, Snapshot};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    pool: String,
    /// Incus's volume type, such as `custom`, `container` or `virtual-machine`.
    #[serde(rename = "type")]
    kind: String,
    name: String,
    timeout_ms: u64,
}

/// What the read answers, as the receipt's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum VolumeRead {
    /// Incus holds no such volume in the pool and project.
    Absent,
    /// The volume as Incus holds it.
    Present {
        /// Its description.
        description: String,
        /// Its configuration, `user.*` and `volatile.*` keys included.
        config: BTreeMap<String, String>,
        /// The URL of each instance, profile or other resource that uses it, as Incus answers them.
        used_by: Vec<String>,
        /// Its snapshots in the order Incus lists them.
        snapshots: Vec<Snapshot>,
    },
}

/// Reads one volume with `GET /1.0/storage-pools/<pool>/volumes/<type>/<name>?project=<project>`, then its snapshot list
/// without recursion, then each snapshot alone for its creation time.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for an Incus error other than a missing
/// volume, or an answer without the fields read; `incus.operation_timeout` past the deadline.
pub fn volume_read(raw: &Value) -> Result<VolumeRead, Failure> {
    let input: Input = input(raw)?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.project, &input.pool, &input.kind, &input.name])?;
    let base = format!("/1.0/storage-pools/{}/volumes/{}/{}", input.pool, input.kind, input.name);
    let url = format!("{base}?project={}", input.project);
    let Some((volume, _)) = client.get(&url)? else { return Ok(VolumeRead::Absent) };
    let malformed = |url: &str, what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if volume["name"] != input.name.as_str() || volume["type"] != input.kind.as_str() {
        return Err(malformed(&url, "another volume's name or type"));
    }
    let description = volume["description"].as_str().ok_or_else(|| malformed(&url, "no description"))?.to_owned();
    let config = volume["config"]
        .as_object()
        .ok_or_else(|| malformed(&url, "no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed(&url, "a config value that is not a string"))?;
    let used_by = match &volume["used_by"] {
        Value::Null => Vec::new(),
        users => users
            .as_array()
            .and_then(|users| users.iter().map(|user| user.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>())
            .ok_or_else(|| malformed(&url, "a used_by that is not a list of strings"))?,
    };

    // The list answers one URL per snapshot, `<volume>/snapshots/<snapshot>`, its name not escaped.
    let list = format!("{base}/snapshots?project={}", input.project);
    let prefix = format!("{base}/snapshots/");
    let (urls, _) = client.get(&list)?.ok_or_else(|| malformed(&list, "no snapshot list"))?;
    let names = match &urls {
        Value::Null => Vec::new(),
        Value::Array(urls) => urls
            .iter()
            .map(|entry| snapshot_name(entry.as_str()?, &prefix, &input.project))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| malformed(&list, "a snapshot URL outside the volume"))?,
        _ => return Err(malformed(&list, "not a list")),
    };
    let mut snapshots = Vec::with_capacity(names.len());
    for name in names {
        // Incus unescapes a volume snapshot's name in the path once, so it is encoded once. The answer must name it back.
        let one = format!("{prefix}{}?project={}", encode(&name), input.project);
        let (snapshot, _) = client.get(&one)?.ok_or_else(|| malformed(&one, "the snapshot is gone"))?;
        if snapshot["name"] != name.as_str() {
            return Err(malformed(&one, "another snapshot's name"));
        }
        let created_at = snapshot["created_at"].as_str().ok_or_else(|| malformed(&one, "no created_at"))?.to_owned();
        snapshots.push(Snapshot { name, created_at });
    }
    Ok(VolumeRead::Present { description, config, used_by, snapshots })
}

/// The snapshot name in one URL of the list, exactly as Incus lists it: `<prefix><name>`, followed by `?project=<project>`
/// or by nothing, as Incus lists it in `default`. A name is refused only when it cannot be one path part.
fn snapshot_name(url: &str, prefix: &str, project: &str) -> Option<String> {
    let rest = url.strip_prefix(prefix)?;
    let name = rest.strip_suffix(format!("?project={project}").as_str()).unwrap_or(rest);
    (!matches!(name, "" | "." | "..") && !name.contains('/')).then(|| name.to_owned())
}

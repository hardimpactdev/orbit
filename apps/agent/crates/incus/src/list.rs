//! `incus.volume.list`: the type and name of each storage volume of one pool in one project. It changes nothing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::API_FAILED;
use crate::volume::owns_storage;
use crate::{connect, input, Failure, NAME};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    pool: String,
    timeout_ms: u64,
    #[serde(default)]
    name_prefix: Option<String>,
}

/// What the list answers, as the receipt's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct VolumeList {
    /// Each volume in the order Incus lists it.
    pub volumes: Vec<Volume>,
}

/// One storage volume of the pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Volume {
    /// Incus's volume type, such as `container`, `custom` or `image`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The volume's name as Incus lists it.
    pub name: String,
}

/// Lists the pool's volumes in the project with one `GET /1.0/storage-pools/<pool>/volumes?project=<project>`, without
/// recursion, so the answer holds one URL per volume and no configuration. With `name_prefix`, only the volumes whose name
/// starts with it.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.project_missing` or
/// `incus.project_storage_not_owned` for a project whose volumes Incus keeps elsewhere; `incus.api_failed` for a missing
/// pool, an Incus error or a URL outside the pool; `incus.operation_timeout` past the deadline.
pub fn volume_list(raw: &Value) -> Result<VolumeList, Failure> {
    let input: Input = input(raw)?;
    if input.name_prefix.as_deref().is_some_and(|prefix| !NAME.is_match(prefix)) {
        return Err(Failure::new("incus.input_invalid", "name_prefix is not the start of an Incus name"));
    }
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.project, &input.pool])?;
    owns_storage(&client, &input.project)?;
    let url = format!("/1.0/storage-pools/{}/volumes?project={}", input.pool, input.project);
    let (urls, _) = client.get(&url)?.ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no such pool")))?;
    let prefix = format!("/1.0/storage-pools/{}/volumes/", input.pool);
    let volumes = match &urls {
        Value::Null => Vec::new(),
        Value::Array(urls) => urls
            .iter()
            .map(|entry| volume(entry.as_str()?, &prefix, &input.project))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: a volume URL outside the pool")))?,
        _ => return Err(Failure::new(API_FAILED, format!("{url}: not a list"))),
    };
    let wanted = input.name_prefix.as_deref().unwrap_or_default();
    Ok(VolumeList { volumes: volumes.into_iter().filter(|volume| volume.name.starts_with(wanted)).collect() })
}

/// The type and name in one URL of the list, `<prefix><type>/<name>`, followed by exactly `?project=<project>` or by nothing:
/// Incus adds the project to a volume of the project and not to one it shares, such as an image's. Incus does not escape the
/// name, so it is taken as listed; one that cannot be one path part is refused.
fn volume(url: &str, prefix: &str, project: &str) -> Option<Volume> {
    let rest = url.strip_prefix(prefix)?;
    let rest = rest.strip_suffix(format!("?project={project}").as_str()).unwrap_or(rest);
    let (kind, name) = rest.split_once('/')?;
    (NAME.is_match(kind) && !matches!(name, "" | "." | "..") && !name.contains(['/', '?']))
        .then(|| Volume { kind: kind.to_owned(), name: name.to_owned() })
}

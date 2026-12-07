//! `incus.volume.read`: the state, description, configuration, users and snapshots of one storage volume. It changes nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::API_FAILED;
use crate::read::encode;
use crate::{connect, input, resources, Failure, Snapshot};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    pool: String,
    /// Incus's volume type.
    #[serde(rename = "type")]
    kind: Kind,
    name: String,
    timeout_ms: u64,
}

/// The volume types Incus keeps in a pool.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    Custom,
    Container,
    VirtualMachine,
    Image,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Container => "container",
            Self::VirtualMachine => "virtual-machine",
            Self::Image => "image",
        }
    }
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
    resources(&[&input.project, &input.pool, &input.name])?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let kind = input.kind.name();
    let base = format!(
        "/1.0/storage-pools/{}/volumes/{kind}/{}",
        encode(&input.pool),
        encode(&input.name)
    );
    let project = encode(&input.project);
    let url = format!("{base}?project={project}");
    let Some((volume, _)) = client.get(&url)? else {
        return Ok(VolumeRead::Absent);
    };
    let malformed = |url: &str, what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if volume["name"] != input.name.as_str() || volume["type"] != kind {
        return Err(malformed(&url, "another volume's name or type"));
    }
    let description = volume["description"]
        .as_str()
        .ok_or_else(|| malformed(&url, "no description"))?
        .to_owned();
    let config = volume["config"]
        .as_object()
        .ok_or_else(|| malformed(&url, "no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed(&url, "a config value that is not a string"))?;
    // Incus answers `null` for a volume nothing uses; a missing field is not an answer of the volume.
    let used_by = match volume
        .get("used_by")
        .ok_or_else(|| malformed(&url, "no used_by"))?
    {
        Value::Null => Vec::new(),
        users => users
            .as_array()
            .and_then(|users| {
                users
                    .iter()
                    .map(|user| user.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| malformed(&url, "a used_by that is not a list of strings"))?,
    };

    // The list answers one URL per snapshot, `<volume>/snapshots/<snapshot>`, its name not escaped.
    let list = format!("{base}/snapshots?project={project}");
    // Incus lists each snapshot URL with the pool, volume and snapshot names as they are, not escaped; the encoded form is
    // taken too.
    let raw = format!(
        "/1.0/storage-pools/{}/volumes/{kind}/{}/snapshots/",
        input.pool, input.name
    );
    let prefixes = [format!("{base}/snapshots/"), raw];
    let (urls, _) = client
        .get(&list)?
        .ok_or_else(|| malformed(&list, "no snapshot list"))?;
    let names = match &urls {
        Value::Null => Vec::new(),
        Value::Array(urls) => urls
            .iter()
            .map(|entry| {
                prefixes
                    .iter()
                    .find_map(|prefix| snapshot_name(entry.as_str()?, prefix, &input.project))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| malformed(&list, "a snapshot URL outside the volume"))?,
        _ => return Err(malformed(&list, "not a list")),
    };
    let mut snapshots = Vec::with_capacity(names.len());
    for name in names {
        // Incus unescapes a volume snapshot's name in the path once, so it is encoded once. The answer must name it back.
        let one = format!("{base}/snapshots/{}?project={project}", encode(&name));
        let (snapshot, _) = client
            .get(&one)?
            .ok_or_else(|| malformed(&one, "the snapshot is gone"))?;
        if snapshot["name"] != name.as_str() {
            return Err(malformed(&one, "another snapshot's name"));
        }
        let created_at = snapshot["created_at"]
            .as_str()
            .ok_or_else(|| malformed(&one, "no created_at"))?
            .to_owned();
        snapshots.push(Snapshot { name, created_at });
    }
    Ok(VolumeRead::Present {
        description,
        config,
        used_by,
        snapshots,
    })
}

/// The snapshot name in one URL of the list, exactly as Incus lists it: `<prefix><name>`, followed by `?project=<project>`,
/// the project as it is or encoded, or by nothing, as Incus lists it in `default`. A name is refused only when it cannot be
/// one path part.
fn snapshot_name(url: &str, prefix: &str, project: &str) -> Option<String> {
    let rest = url.strip_prefix(prefix)?;
    let name = [project.to_owned(), encode(project)]
        .iter()
        .find_map(|project| rest.strip_suffix(format!("?project={project}").as_str()))
        .unwrap_or(rest);
    (!matches!(name, "" | "." | "..") && !name.contains('/')).then(|| name.to_owned())
}

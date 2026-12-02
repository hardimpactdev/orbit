//! `incus.volume.list`: the type and name of each storage volume of one pool in one project. It changes nothing.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::API_FAILED;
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
    /// The volume's name, decoded from the URL Incus lists it by.
    pub name: String,
}

/// Lists the pool's volumes as Incus answers them for the project, with one
/// `GET /1.0/storage-pools/<pool>/volumes?project=<project>` without recursion, so the answer holds one URL per volume and no
/// configuration. That is the project's own volumes and those Incus shares with it, such as an image's, or the `default`
/// project's custom volumes when the project lacks `features.storage.volumes`. With `name_prefix`, only the volumes whose
/// decoded name starts with it.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.api_failed` for a missing project or pool, an Incus
/// error or a URL outside the pool; `incus.operation_timeout` past the deadline.
pub fn volume_list(raw: &Value) -> Result<VolumeList, Failure> {
    let input: Input = input(raw)?;
    if input.name_prefix.as_deref().is_some_and(|prefix| prefix.is_empty() || !plain_name(prefix)) {
        return Err(Failure::new("incus.input_invalid", "name_prefix is empty or holds a separator, a space or a control character"));
    }
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.project, &input.pool])?;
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
/// Incus adds the project to a volume of the project and not to one it shares, such as an image's. Incus percent-encodes the
/// name, so `a#b` is listed as `a%23b`; the name is decoded, and one that does not decode to a name without a separator, a
/// space or a control character is refused.
fn volume(url: &str, prefix: &str, project: &str) -> Option<Volume> {
    let rest = url.strip_prefix(prefix)?;
    let rest = rest.strip_suffix(format!("?project={project}").as_str()).unwrap_or(rest);
    let (kind, encoded) = rest.split_once('/')?;
    if !NAME.is_match(kind) || encoded.contains(['/', '?']) {
        return None;
    }
    let name = decode(encoded)?;
    (!matches!(name.as_str(), "" | "." | "..") && plain_name(&name)).then(|| Volume { kind: kind.to_owned(), name })
}

/// Whether a name, or the start of one, holds no separator, no white space and no control character, as Incus refuses them.
fn plain_name(name: &str) -> bool {
    !name.chars().any(|character| character == '/' || character.is_whitespace() || character.is_control())
}

/// Decodes the percent escapes of one URL path or query string; `None` for a broken escape or bytes that are not UTF-8.
pub(crate) fn decode(encoded: &str) -> Option<String> {
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let hex = bytes.get(index + 1..index + 3).filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))?;
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

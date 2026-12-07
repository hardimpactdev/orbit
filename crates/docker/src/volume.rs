//! `docker.volume.ensure`: one named Docker volume, present or absent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{invalid, system, target, unexpected};
use crate::Failure;

/// The most ownership labels one order may name.
const MAX_LABELS: usize = 32;
/// The most bytes in one label key or value.
const MAX_LABEL_BYTES: usize = 256;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Presence,
    /// Labels that mark this volume. The order names every key and value. Create writes them. A delete requires them.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Present,
    Absent,
}

/// What a volume inspect reports that this primitive uses.
struct Inspected {
    name: String,
    /// `UsageData.RefCount`. `-1` means Docker did not count containers.
    ref_count: i64,
    labels: BTreeMap<String, String>,
    /// The whole inspect answer, for [`volume_path`]'s driver, scope, options and mount point.
    body: Value,
}

/// Converges one named Docker volume and answers the number of changes. A repeat answers 0.
///
/// `present` creates a missing volume with the order's labels and leaves an existing matching volume's data in place.
/// `absent` removes the volume only when Docker reports that name, the labels the order names are present with those
/// values, and no container mounts it. A missing volume ordered `absent` is 0 changes.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.volume_unrelated` when the inspected volume
/// is not the named one; `docker.volume_label_mismatch` when a label the order names is missing or different;
/// `docker.volume_in_use` when a container mounts it or Docker refuses the delete; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the volume
/// does not read back as ordered.
pub fn volume_ensure(input: &Value) -> Result<u32, Failure> {
    let input: VolumeInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !labels_valid(&input.labels) {
        return Err(invalid("labels"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let found = inspect(&docker, &input.name)?;
    match input.state {
        Presence::Present => present(&docker, &input.name, &input.labels, found),
        Presence::Absent => absent(&docker, &input.name, &input.labels, found),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PathInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    /// Labels the volume must carry with these values.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
}

/// The node path of a default local volume's data: `<DockerRootDir>/volumes/<name>/_data`. It answers only when Docker
/// reports that name with the local driver, local scope and no driver options, a `Mountpoint` at exactly that path, and
/// every label the order names. It changes nothing.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.volume_missing` when Docker holds no volume
/// of that name; `docker.volume_unrelated` or `docker.volume_label_mismatch` as [`volume_ensure`];
/// `docker.volume_provenance` when the driver, scope, options or mount point differ; `docker.api_failed` for a request
/// Docker refuses or answers unexpectedly; `docker.timeout` past the budget.
pub fn volume_path(input: &Value) -> Result<PathBuf, Failure> {
    let input: PathInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !labels_valid(&input.labels) {
        return Err(invalid("labels"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let Some(found) = inspect(&docker, &input.name)? else {
        return Err(Failure::new(
            "docker.volume_missing",
            format!("{} is missing", input.name),
        ));
    };
    same_volume(&input.name, &input.labels, &found)?;
    let info = docker.request("GET", "/info")?;
    let root = match &info {
        Answer { status: 200, body } => body
            .get("DockerRootDir")
            .and_then(Value::as_str)
            .filter(|root| root.starts_with('/'))
            .ok_or_else(|| Failure::new(API_FAILED, "/info: no DockerRootDir"))?,
        other => return Err(unexpected("/info", other)),
    };
    let path = Path::new(root)
        .join("volumes")
        .join(&input.name)
        .join("_data");
    let options_empty = match found.body.get("Options") {
        None | Some(Value::Null) => true,
        Some(Value::Object(options)) => options.is_empty(),
        Some(_) => false,
    };
    if found.body.get("Driver").and_then(Value::as_str) != Some("local")
        || found.body.get("Scope").and_then(Value::as_str) != Some("local")
        || !options_empty
        || found.body.get("Mountpoint").and_then(Value::as_str) != path.to_str()
    {
        return Err(Failure::new(
            "docker.volume_provenance",
            format!("{} is not a default local volume", input.name),
        ));
    }
    Ok(path)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamesInput {
    #[serde(default)]
    socket: Option<String>,
    /// Labels each listed volume carries with these values.
    labels: BTreeMap<String, String>,
    timeout_seconds: u64,
}

/// The most volumes one list answers.
const MAX_LISTED: usize = 64;

/// The names of every volume that carries each of the order's labels with its value, sorted. It changes nothing.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.api_failed` for a request Docker refuses or
/// answers unexpectedly, or more than 64 volumes; `docker.timeout` past the budget.
pub fn volume_names(input: &Value) -> Result<Vec<String>, Failure> {
    let input: NamesInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !labels_valid(&input.labels)
        || input
            .labels
            .iter()
            .any(|(key, value)| key.contains('=') || value.contains(['"', '\\']))
    {
        return Err(invalid("labels"));
    }
    // A name only the budget and the socket are checked against.
    target(input.socket.as_deref(), "list", input.timeout_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let filters = json!({
        "label": input.labels.iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>()
    });
    let url = format!("/volumes?filters={}", encode(&filters.to_string()));
    let answer = docker.request("GET", &url)?;
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    let items = match answer.body.get("Volumes") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(Failure::new(
                API_FAILED,
                format!("{url}: Volumes is not an array"),
            ))
        }
    };
    if items.len() > MAX_LISTED {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: {} volumes", items.len()),
        ));
    }
    let mut names = Vec::with_capacity(items.len());
    for item in &items {
        let name = item
            .get("Name")
            .and_then(Value::as_str)
            .filter(|name| crate::container::name_ok(name))
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: an entry without a name")))?;
        // Docker filters by label; each entry is checked again so a list never names a volume the order does not own.
        let labels = read_labels(item)
            .map_err(|detail| Failure::new(API_FAILED, format!("{url}: {detail}")))?;
        if labels_match(&labels, &input.labels) {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// One to [`MAX_LABELS`] entries. Each key and value is non-empty, at most [`MAX_LABEL_BYTES`] bytes, and holds no space
/// or control character.
fn labels_valid(labels: &BTreeMap<String, String>) -> bool {
    !labels.is_empty()
        && labels.len() <= MAX_LABELS
        && labels
            .iter()
            .all(|(key, value)| label_text(key) && label_text(value))
}

fn label_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_LABEL_BYTES
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn present(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    found: Option<Inspected>,
) -> Result<u32, Failure> {
    if let Some(found) = found {
        // A different volume is not this one, so it is not kept in its place and it is not created over.
        same_volume(name, labels, &found)?;
        // Read it again and leave it: creating an existing volume is not this order's job, so its data stays.
        confirm(docker, name, labels, Presence::Present)?;
        return Ok(0);
    }
    let body = serde_json::to_vec(&json!({"Name": name, "Driver": "local", "Labels": labels}))
        .expect("a volume name is JSON");
    match docker.request_json("POST", "/volumes/create", &body)? {
        Answer { status: 201, .. } => {}
        other => return Err(unexpected("/volumes/create", &other)),
    }
    confirm(docker, name, labels, Presence::Present)?;
    Ok(1)
}

fn absent(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    found: Option<Inspected>,
) -> Result<u32, Failure> {
    let Some(found) = found else { return Ok(0) };
    // Name and labels before any delete. A volume someone else created under this name is left in place.
    same_volume(name, labels, &found)?;
    if found.ref_count > 0 || mounted(docker, name)? {
        return Err(Failure::new(
            "docker.volume_in_use",
            format!("{name} is in use"),
        ));
    }
    let url = format!("/volumes/{name}");
    let changes = match docker.request("DELETE", &url)? {
        Answer { status: 204, .. } => 1,
        Answer { status: 404, .. } => 0,
        Answer { status: 409, .. } => {
            return Err(Failure::new(
                "docker.volume_in_use",
                format!("{name} is in use"),
            ))
        }
        other => return Err(unexpected(&url, &other)),
    };
    confirm(docker, name, labels, Presence::Absent)?;
    Ok(changes)
}

/// The named volume for `Present`, or its absence. A different `Name`, or labels other than the order's, is never this volume.
fn confirm(
    docker: &NodeSystem,
    name: &str,
    labels: &BTreeMap<String, String>,
    state: Presence,
) -> Result<(), Failure> {
    match (state, inspect(docker, name)?) {
        (Presence::Present, Some(found))
            if found.name == name && labels_match(&found.labels, labels) =>
        {
            Ok(())
        }
        (Presence::Absent, None) => Ok(()),
        (_, Some(found)) if found.name != name => Err(Failure::new(
            "docker.volume_unrelated",
            format!("{name} is not {}", found.name),
        )),
        _ => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{name} reads back wrong"),
        )),
    }
}

/// The inspected volume is the named one, and every label the order names is present with the same value.
fn same_volume(
    name: &str,
    labels: &BTreeMap<String, String>,
    found: &Inspected,
) -> Result<(), Failure> {
    if found.name != name {
        return Err(Failure::new(
            "docker.volume_unrelated",
            format!("{name} is not {}", found.name),
        ));
    }
    if !labels_match(&found.labels, labels) {
        return Err(Failure::new(
            "docker.volume_label_mismatch",
            format!("{name} labels differ"),
        ));
    }
    Ok(())
}

/// Every label `expected` names is on `found` with the same value. Labels `expected` does not name are not compared.
fn labels_match(found: &BTreeMap<String, String>, expected: &BTreeMap<String, String>) -> bool {
    expected
        .iter()
        .all(|(key, value)| found.get(key) == Some(value))
}

/// Whether any container mounts `name`. Docker's volume inspect often leaves `RefCount` at -1, so the container list is
/// the check that refuses an in-use volume before a delete.
fn mounted(docker: &NodeSystem, name: &str) -> Result<bool, Failure> {
    let filters = serde_json::json!({"volume": {name: true}}).to_string();
    let url = format!("/containers/json?all=1&filters={}", encode(&filters));
    match docker.request("GET", &url)? {
        Answer { status: 200, body } => match body.as_array() {
            Some(containers) => Ok(!containers.is_empty()),
            None => Err(Failure::new(
                API_FAILED,
                format!("{url}: a list that is not an array"),
            )),
        },
        other => Err(unexpected(&url, &other)),
    }
}

fn inspect(docker: &NodeSystem, name: &str) -> Result<Option<Inspected>, Failure> {
    let url = format!("/volumes/{name}");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let reported = match answer.body.pointer("/Name").and_then(Value::as_str) {
        Some(reported) if !reported.is_empty() => reported.to_owned(),
        _ => return Err(Failure::new(API_FAILED, format!("{url}: no Name"))),
    };
    let ref_count = answer
        .body
        .pointer("/UsageData/RefCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let labels = read_labels(&answer.body)
        .map_err(|detail| Failure::new(API_FAILED, format!("{url}: {detail}")))?;
    Ok(Some(Inspected {
        name: reported,
        ref_count,
        labels,
        body: answer.body,
    }))
}

/// `Labels` as a string map. A missing field or `null` is an empty map.
fn read_labels(body: &Value) -> Result<BTreeMap<String, String>, String> {
    match body.get("Labels") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => {
            let mut labels = BTreeMap::new();
            for (key, value) in map {
                let Some(text) = value.as_str() else {
                    return Err("a label value is not a string".to_owned());
                };
                labels.insert(key.clone(), text.to_owned());
            }
            Ok(labels)
        }
        Some(_) => Err("Labels is not an object".to_owned()),
    }
}

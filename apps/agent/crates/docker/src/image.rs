//! `docker.image.ensure`: one image present at a digest the order names, or absent.

use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{invalid, system, unexpected};
use crate::Failure;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImageInput {
    #[serde(default)]
    socket: Option<String>,
    /// The repository to pull. It is not a tag and not a digest.
    name: String,
    /// `sha256:` and 64 hex digits, the digest the order names.
    digest: String,
    state: Presence,
    timeout_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Present,
    Absent,
}

/// What an image inspect reports that this primitive compares.
struct Inspected {
    id: String,
    digests: Vec<String>,
}

/// The local image id for a manifest digest, and the destinations its `Config.Volumes` declares.
pub(crate) struct Resolved {
    pub(crate) id: String,
    pub(crate) volumes: BTreeSet<String>,
}

/// Converges one image to the digest the order names and answers the number of changes. A repeat of the same digest
/// answers 0.
///
/// `present` pulls only when that digest is not already local. `absent` removes that image only. A missing image ordered
/// `absent` is 0 changes.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.pull_failed` when the pull does not fetch the
/// digest, with a stable detail that omits the registry message; `docker.image_in_use` when any container, stopped ones
/// included, uses the local image id, or Docker refuses the remove; `docker.api_failed` for another request Docker
/// refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch` when the image does not
/// read back as ordered.
pub fn image_ensure(input: &Value) -> Result<u32, Failure> {
    let input: ImageInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    budget(input.socket.as_deref(), input.timeout_seconds)?;
    if !repository_ok(&input.name) {
        return Err(invalid("name"));
    }
    if !digest_ok(&input.digest) {
        return Err(invalid("digest"));
    }
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let found = inspect(&docker, &input.name, &input.digest)?;
    match input.state {
        Presence::Present => present(&docker, &input.name, &input.digest, found.as_ref()),
        Presence::Absent => absent(&docker, &input.name, &input.digest, found.as_ref()),
    }
}

fn present(
    docker: &NodeSystem,
    name: &str,
    digest: &str,
    found: Option<&Inspected>,
) -> Result<u32, Failure> {
    if found.is_some_and(|found| holds(found, digest)) {
        return match inspect(docker, name, digest)? {
            Some(again) if holds(&again, digest) => Ok(0),
            _ => Err(Failure::new(
                "docker.readback_mismatch",
                format!("{name}@{digest} is not present"),
            )),
        };
    }
    let url = format!(
        "/images/create?fromImage={}&tag={}",
        encode(name),
        encode(digest)
    );
    docker.pull(&url)?;
    match inspect(docker, name, digest)? {
        Some(found) if holds(&found, digest) => Ok(1),
        _ => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{name}@{digest} is not present"),
        )),
    }
}

fn absent(
    docker: &NodeSystem,
    name: &str,
    digest: &str,
    found: Option<&Inspected>,
) -> Result<u32, Failure> {
    let Some(found) = found else {
        return match inspect(docker, name, digest)? {
            None => Ok(0),
            Some(_) => Err(Failure::new(
                "docker.readback_mismatch",
                format!("{name}@{digest} is still there"),
            )),
        };
    };
    if !holds(found, digest) {
        return Err(Failure::new(
            API_FAILED,
            format!("{name}@{digest} is not that image"),
        ));
    }
    // Docker's classic store checks a container conflict only when this is the image's last reference, so a delete of
    // one repository digest can untag it while another reference and a container remain. Refuse that before DELETE.
    if container_uses(docker, &found.id)? {
        return Err(Failure::new(
            "docker.image_in_use",
            format!("{name}@{digest} is in use"),
        ));
    }
    let url = format!("/images/{}", encode(&format!("{name}@{digest}")));
    let changes = match docker.request("DELETE", &url)? {
        Answer {
            status: 200 | 204, ..
        } => 1,
        Answer { status: 404, .. } => 0,
        Answer { status: 409, .. } => {
            return Err(Failure::new(
                "docker.image_in_use",
                format!("{name}@{digest} is in use"),
            ))
        }
        other => return Err(unexpected(&url, &other)),
    };
    match inspect(docker, name, digest)? {
        None => Ok(changes),
        Some(_) => Err(Failure::new(
            "docker.readback_mismatch",
            format!("{name}@{digest} is still there"),
        )),
    }
}

/// The local image id and declared volume paths for `digest`. A bare digest is not a create reference: on the classic
/// store it addresses the image id, which can differ from the manifest digest.
///
/// # Errors
///
/// `docker.api_failed` when the digest is not local, names more than one image, or an inspect is not that image.
pub(crate) fn resolve(docker: &NodeSystem, digest: &str) -> Result<Resolved, Failure> {
    let id = local_id(docker, digest)?;
    let volumes = declared_volumes(docker, &id)?;
    Ok(Resolved { id, volumes })
}

/// The image id whose own id or `RepoDigests` is `digest`.
fn local_id(docker: &NodeSystem, digest: &str) -> Result<String, Failure> {
    let url = "/images/json?digests=1";
    let answer = docker.request("GET", url)?;
    if answer.status != 200 {
        return Err(unexpected(url, &answer));
    }
    let Some(items) = answer.body.as_array() else {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: a list that is not an array"),
        ));
    };
    let mut ids = BTreeSet::new();
    for item in items {
        let Some(id) = item.get("Id").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
            continue;
        };
        if id == digest || repo_has(item, digest) {
            ids.insert(id.to_owned());
        }
    }
    match (ids.pop_first(), ids.pop_first()) {
        (Some(id), None) => Ok(id),
        (None, _) => Err(Failure::new(API_FAILED, format!("{digest} is not local"))),
        (Some(_), Some(_)) => Err(Failure::new(
            API_FAILED,
            format!("{digest} names more than one image"),
        )),
    }
}

fn repo_has(item: &Value, digest: &str) -> bool {
    item.get("RepoDigests")
        .and_then(Value::as_array)
        .is_some_and(|digests| {
            digests.iter().filter_map(Value::as_str).any(|held| {
                held == digest
                    || held
                        .rsplit_once('@')
                        .is_some_and(|(_, tail)| tail == digest)
            })
        })
}

/// Destinations declared by `Config.Volumes` of the image `id`.
fn declared_volumes(docker: &NodeSystem, id: &str) -> Result<BTreeSet<String>, Failure> {
    let url = format!("/images/{}/json", encode(id));
    let answer = docker.request("GET", &url)?;
    if answer.status != 200 {
        return Err(unexpected(&url, &answer));
    }
    match answer.body.get("Id").and_then(Value::as_str) {
        Some(found) if found == id => {}
        _ => {
            return Err(Failure::new(API_FAILED, format!("{url}: Id is not {id}")));
        }
    }
    Ok(answer
        .body
        .pointer("/Config/Volumes")
        .and_then(Value::as_object)
        .map(|paths| {
            paths
                .keys()
                .filter(|path| !path.is_empty())
                .cloned()
                .collect()
        })
        .unwrap_or_default())
}

/// Whether any container, stopped ones included, was created from the local image `id`.
fn container_uses(docker: &NodeSystem, id: &str) -> Result<bool, Failure> {
    let url = "/containers/json?all=1";
    let answer = docker.request("GET", url)?;
    if answer.status != 200 {
        return Err(unexpected(url, &answer));
    }
    let Some(items) = answer.body.as_array() else {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: a list that is not an array"),
        ));
    };
    Ok(items.iter().any(|item| {
        item.get("ImageID")
            .and_then(Value::as_str)
            .is_some_and(|image| same_id(image, id))
    }))
}

fn same_id(left: &str, right: &str) -> bool {
    let left = left.strip_prefix("sha256:").unwrap_or(left);
    let right = right.strip_prefix("sha256:").unwrap_or(right);
    !left.is_empty() && left == right
}

/// The digest is local when it is the image id or one of its repository digests.
fn holds(found: &Inspected, digest: &str) -> bool {
    found.id == digest
        || found.digests.iter().any(|held| {
            held == digest
                || held
                    .rsplit_once('@')
                    .is_some_and(|(_, tail)| tail == digest)
        })
}

fn inspect(docker: &NodeSystem, name: &str, digest: &str) -> Result<Option<Inspected>, Failure> {
    let url = format!("/images/{}/json", encode(&format!("{name}@{digest}")));
    let answer = docker.request("GET", &url)?;
    match answer.status {
        200 => {}
        404 => return Ok(None),
        _ => return Err(unexpected(&url, &answer)),
    }
    let id = answer
        .body
        .pointer("/Id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let digests: Vec<String> = answer
        .body
        .pointer("/RepoDigests")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if id.is_empty() && digests.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: no Id or RepoDigests"),
        ));
    }
    Ok(Some(Inspected { id, digests }))
}

/// A repository name: a registry and path Docker can pull, with no tag and no digest.
fn budget(socket: Option<&str>, timeout: u64) -> Result<(), Failure> {
    if socket.is_some_and(|socket| {
        !socket.starts_with('/') || socket.split('/').any(|part| part == "..")
    }) {
        return Err(invalid("socket"));
    }
    if timeout == 0 || timeout > 600 {
        return Err(invalid("timeout_seconds"));
    }
    Ok(())
}

fn repository_ok(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 255
        || name.contains("..")
        || name.contains("//")
        || name.contains('@')
    {
        return false;
    }
    let mut first = true;
    for segment in name.split('/') {
        if segment.is_empty()
            || segment.starts_with(['.', '-', '_'])
            || segment.ends_with(['.', '-', '_'])
        {
            return false;
        }
        let body = if first {
            match segment.split_once(':') {
                Some((host, port))
                    if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
                {
                    host
                }
                Some(_) => return false,
                None => segment,
            }
        } else if segment.contains(':') {
            return false;
        } else {
            segment
        };
        if body.is_empty()
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return false;
        }
        first = false;
    }
    true
}

/// `sha256:` and 64 lower-case hex digits.
pub(crate) fn digest_ok(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

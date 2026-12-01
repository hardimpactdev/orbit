//! `docker.volume.ensure`: one named Docker volume, present or absent.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED};
use crate::container::{invalid, system, target, unexpected};
use crate::Failure;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Presence,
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
}

/// Converges one named Docker volume and answers the number of changes. A repeat answers 0.
///
/// `present` creates a missing volume and leaves an existing volume's data in place. `absent` removes the volume only
/// when Docker reports that exact name and no container mounts it. A missing volume ordered `absent` is 0 changes.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape; `docker.volume_unrelated` when the inspected volume
/// is not the named one; `docker.volume_in_use` when a container mounts it or Docker refuses the delete; `docker.api_failed`
/// for a request Docker refuses or answers unexpectedly; `docker.timeout` past the budget; `docker.readback_mismatch`
/// when the volume does not read back as ordered.
pub fn volume_ensure(input: &Value) -> Result<u32, Failure> {
    let input: VolumeInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let found = inspect(&docker, &input.name)?;
    match input.state {
        Presence::Present => present(&docker, &input.name, found),
        Presence::Absent => absent(&docker, &input.name, found),
    }
}

fn present(docker: &NodeSystem, name: &str, found: Option<Inspected>) -> Result<u32, Failure> {
    if let Some(found) = found {
        // A different volume is not this one, so it is not kept in its place and it is not created over.
        same_volume(name, &found)?;
        // Read it again and leave it: creating an existing volume is not this order's job, so its data stays.
        confirm(docker, name, Presence::Present)?;
        return Ok(0);
    }
    let body = serde_json::to_vec(&json!({"Name": name, "Driver": "local"}))
        .expect("a volume name is JSON");
    match docker.request_json("POST", "/volumes/create", &body)? {
        Answer { status: 201, .. } => {}
        other => return Err(unexpected("/volumes/create", &other)),
    }
    confirm(docker, name, Presence::Present)?;
    Ok(1)
}

fn absent(docker: &NodeSystem, name: &str, found: Option<Inspected>) -> Result<u32, Failure> {
    let Some(found) = found else { return Ok(0) };
    same_volume(name, &found)?;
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
    confirm(docker, name, Presence::Absent)?;
    Ok(changes)
}

/// The named volume for `Present`, or its absence. A different `Name` is never treated as this volume.
fn confirm(docker: &NodeSystem, name: &str, state: Presence) -> Result<(), Failure> {
    match (state, inspect(docker, name)?) {
        (Presence::Present, Some(found)) if found.name == name => Ok(()),
        (Presence::Absent, None) => Ok(()),
        (_, Some(found)) if found.name != name => {
            Err(Failure::new("docker.volume_unrelated", format!("{name} is not {}", found.name)))
        }
        _ => Err(Failure::new("docker.readback_mismatch", format!("{name} reads back wrong"))),
    }
}

fn same_volume(name: &str, found: &Inspected) -> Result<(), Failure> {
    if found.name != name {
        return Err(Failure::new(
            "docker.volume_unrelated",
            format!("{name} is not {}", found.name),
        ));
    }
    Ok(())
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
    Ok(Some(Inspected {
        name: reported,
        ref_count,
    }))
}

/// Encodes `text` for one query value.
fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(char::from(byte)),
            _ => write!(out, "%{byte:02X}").expect("a byte formats"),
        }
    }
    out
}

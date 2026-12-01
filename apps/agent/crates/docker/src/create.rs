//! The `create` input of `docker.container.ensure`: one container from a pinned image.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt as _;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{encode, Answer, NodeSystem, API_FAILED};
use crate::container::{
    invalid, name_ok, refuse_auto_remove, system, target, unexpected, WhenStopped,
};
use crate::image::digest_ok;
use crate::Failure;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: Converge,
    /// `sha256:` and 64 hex digits. Docker receives it as the image id.
    image: String,
    #[serde(default)]
    mounts: Vec<MountInput>,
    /// Absolute path of a mode `0600` file. Its bytes never leave this function except as the create request's `Env`.
    #[serde(default)]
    env: Option<String>,
    timeout_seconds: u64,
    create: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Converge {
    Running,
    Stopped,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MountInput {
    #[serde(rename = "type")]
    kind: MountKind,
    source: String,
    target: String,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MountKind {
    Bind,
    Volume,
}

#[derive(Clone, PartialEq, Eq)]
struct Mount {
    kind: MountKind,
    source: String,
    target: String,
    read_only: bool,
}

struct Spec {
    id: String,
    status: String,
    auto_remove: bool,
    image: String,
    config_image: String,
    mounts: Vec<Mount>,
    env: Vec<String>,
}

struct Want<'a> {
    name: &'a str,
    image: &'a str,
    state: Converge,
    mounts: &'a [Mount],
    env: Option<&'a [String]>,
}

/// Creates or converges one container when the order sets `create`. A repeat that already matches answers 0.
///
/// Mounts and the env file are checked before any request, so a bad mount does not replace a container. Env values are
/// read from the named file and sent only as the create body's `Env`. They are not written into an error.
///
/// # Errors
///
/// `docker.input_invalid` for an input outside the admitted shape, including an env file that is not mode `0600`;
/// `docker.mount_invalid` for a mount this host cannot use; `docker.container_auto_remove` and
/// `docker.container_state_unsupported` before a replace or a state change; `docker.api_failed` when Docker refuses a
/// request; `docker.timeout` past the budget; `docker.readback_mismatch` when the container does not read back as ordered.
pub(crate) fn ensure(input: &Value) -> Result<u32, Failure> {
    if input
        .as_object()
        .is_some_and(|fields| fields.values().any(Value::is_null))
    {
        return Err(invalid("an explicit null"));
    }
    let input: CreateInput =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    if !input.create {
        return Err(invalid("create must be true"));
    }
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if !digest_ok(&input.image) {
        return Err(invalid("image"));
    }
    let mounts = checked_mounts(&input.mounts)?;
    let env = input.env.as_deref().map(read_env).transpose()?;
    let docker = system(input.socket.as_deref(), input.timeout_seconds);
    let want = Want {
        name: &input.name,
        image: &input.image,
        state: input.state,
        mounts: &mounts,
        env: env.as_deref(),
    };
    let found = read_spec(&docker, want.name)?;
    let changes = match &found {
        None => {
            make(&docker, &want)?;
            1
        }
        Some(found) if settled(found, &want) => 0,
        Some(found) if differs(found, &want) => {
            replace(&docker, &want, found)?;
            1
        }
        Some(found) => {
            move_state(&docker, &want, found)?;
            1
        }
    };
    confirm(&docker, &want)?;
    Ok(changes)
}

fn settled(found: &Spec, want: &Want<'_>) -> bool {
    !differs(found, want) && status_ok(&found.status, want.state)
}

fn differs(found: &Spec, want: &Want<'_>) -> bool {
    drift(found, want).is_some()
}

fn drift(found: &Spec, want: &Want<'_>) -> Option<&'static str> {
    if found.image != want.image && found.config_image != want.image {
        return Some("image differs");
    }
    if !same_mounts(&found.mounts, want.mounts) {
        return Some("mounts differ");
    }
    if !env_matches(&found.env, want.env) {
        return Some("env differs");
    }
    None
}

fn status_ok(status: &str, state: Converge) -> bool {
    match state {
        Converge::Running => status == "running",
        Converge::Stopped => status == "exited" || status == "created",
    }
}

fn same_mounts(found: &[Mount], want: &[Mount]) -> bool {
    let mut found = found.to_vec();
    let mut want = want.to_vec();
    found.sort_by(|left, right| left.target.cmp(&right.target));
    want.sort_by(|left, right| left.target.cmp(&right.target));
    found == want
}

fn env_matches(found: &[String], want: Option<&[String]>) -> bool {
    let Some(want) = want else { return true };
    want.iter().all(|pair| found.contains(pair))
}

fn replace(docker: &NodeSystem, want: &Want<'_>, found: &Spec) -> Result<(), Failure> {
    let when_stopped = if found.auto_remove {
        WhenStopped::Removed
    } else {
        WhenStopped::Kept
    };
    refuse_auto_remove(want.name, when_stopped)?;
    if !matches!(found.status.as_str(), "running" | "exited" | "created") {
        return Err(unsupported(want.name, &found.status));
    }
    if found.status == "running" {
        post(docker, &format!("/containers/{}/stop", found.id))?;
    }
    let url = format!("/containers/{}?v=false&force=false", found.id);
    match docker.request("DELETE", &url)? {
        Answer {
            status: 204 | 404, ..
        } => {}
        other => return Err(unexpected(&url, &other)),
    }
    make(docker, want)
}

fn move_state(docker: &NodeSystem, want: &Want<'_>, found: &Spec) -> Result<(), Failure> {
    let when_stopped = if found.auto_remove {
        WhenStopped::Removed
    } else {
        WhenStopped::Kept
    };
    refuse_auto_remove(want.name, when_stopped)?;
    let url = match (want.state, found.status.as_str()) {
        (Converge::Running, "exited" | "created") => format!("/containers/{}/start", found.id),
        (Converge::Stopped, "running") => format!("/containers/{}/stop", found.id),
        (_, status) => return Err(unsupported(want.name, status)),
    };
    post(docker, &url)
}

fn make(docker: &NodeSystem, want: &Want<'_>) -> Result<(), Failure> {
    let url = format!("/containers/create?name={}", encode(want.name));
    let bytes = serde_json::to_vec(&spec_body(want)).map_err(|_| {
        Failure::new(
            API_FAILED,
            format!("{url}: the request could not be encoded"),
        )
    })?;
    let id = match docker.request_json("POST", &url, &bytes)? {
        Answer { status: 201, body } => body
            .get("Id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: HTTP 201 with no Id")))?,
        Answer { status, .. } => {
            return Err(Failure::new(API_FAILED, format!("{url}: HTTP {status}")))
        }
    };
    if want.state == Converge::Running {
        post(docker, &format!("/containers/{id}/start"))?;
    }
    Ok(())
}

fn spec_body(want: &Want<'_>) -> Value {
    let mounts: Vec<Value> = want
        .mounts
        .iter()
        .map(|mount| {
            json!({
                "Type": match mount.kind { MountKind::Bind => "bind", MountKind::Volume => "volume" },
                "Source": mount.source,
                "Target": mount.target,
                "ReadOnly": mount.read_only,
            })
        })
        .collect();
    let mut spec = json!({"Image": want.image, "HostConfig": {"Mounts": mounts}});
    if let Some(env) = want.env {
        spec["Env"] = json!(env);
    }
    spec
}

fn confirm(docker: &NodeSystem, want: &Want<'_>) -> Result<(), Failure> {
    let Some(found) = read_spec(docker, want.name)? else {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} is missing", want.name),
        ));
    };
    if let Some(why) = drift(&found, want) {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{}: {why}", want.name),
        ));
    }
    if !status_ok(&found.status, want.state) {
        return Err(Failure::new(
            "docker.readback_mismatch",
            format!("{} is {}", want.name, found.status),
        ));
    }
    Ok(())
}

fn read_spec(docker: &NodeSystem, name: &str) -> Result<Option<Spec>, Failure> {
    let url = format!("/containers/{name}/json");
    let answer = docker.request("GET", &url)?;
    match answer.status {
        404 => return Ok(None),
        200 => {}
        _ => return Err(unexpected(&url, &answer)),
    }
    let reported = answer
        .body
        .get("Name")
        .and_then(Value::as_str)
        .unwrap_or("");
    if reported != format!("/{name}") {
        return Err(Failure::new(
            API_FAILED,
            format!("{url}: Name is not /{name}"),
        ));
    }
    let id = answer
        .body
        .get("Id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no Id")))?
        .to_owned();
    let status = answer
        .body
        .pointer("/State/Status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if status.is_empty() {
        return Err(Failure::new(API_FAILED, format!("{url}: no State.Status")));
    }
    let auto_remove = answer
        .body
        .pointer("/HostConfig/AutoRemove")
        .and_then(Value::as_bool)
        .ok_or_else(|| Failure::new(API_FAILED, format!("{url}: no HostConfig.AutoRemove")))?;
    let image = answer
        .body
        .get("Image")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let config_image = answer
        .body
        .pointer("/Config/Image")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mounts = mounts_of(&answer.body)?;
    let env = answer
        .body
        .pointer("/Config/Env")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(Spec {
        id,
        status,
        auto_remove,
        image,
        config_image,
        mounts,
        env,
    }))
}

fn mounts_of(body: &Value) -> Result<Vec<Mount>, Failure> {
    let Some(items) = body.get("Mounts").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    items.iter().map(one_mount).collect()
}

fn one_mount(value: &Value) -> Result<Mount, Failure> {
    let kind = match value.get("Type").and_then(Value::as_str) {
        Some("bind") => MountKind::Bind,
        Some("volume") => MountKind::Volume,
        _ => return Err(Failure::new(API_FAILED, "a mount of an unknown type")),
    };
    let target = value
        .get("Destination")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let source = match kind {
        MountKind::Volume => value
            .get("Name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(""),
        MountKind::Bind => value.get("Source").and_then(Value::as_str).unwrap_or(""),
    }
    .to_owned();
    let read_only = !value.get("RW").and_then(Value::as_bool).unwrap_or(true);
    if source.is_empty() || target.is_empty() {
        return Err(Failure::new(
            API_FAILED,
            "a mount without a source or a target",
        ));
    }
    Ok(Mount {
        kind,
        source,
        target,
        read_only,
    })
}

fn checked_mounts(mounts: &[MountInput]) -> Result<Vec<Mount>, Failure> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let at = mount.target.as_str();
        if !path_ok(at) {
            return Err(mount_invalid(at, "target"));
        }
        if !seen.insert(at.to_owned()) {
            return Err(mount_invalid(at, "a duplicate target"));
        }
        match mount.kind {
            MountKind::Bind => {
                if !path_ok(&mount.source) || std::fs::symlink_metadata(&mount.source).is_err() {
                    return Err(mount_invalid(at, "source"));
                }
            }
            MountKind::Volume => {
                if !name_ok(&mount.source) {
                    return Err(mount_invalid(at, "source"));
                }
            }
        }
        out.push(Mount {
            kind: mount.kind,
            source: mount.source.clone(),
            target: mount.target.clone(),
            read_only: mount.read_only,
        });
    }
    Ok(out)
}

/// An absolute path with no empty, `.` or `..` segment, and not `/` alone.
fn path_ok(path: &str) -> bool {
    path.starts_with('/')
        && path != "/"
        && !path.chars().any(char::is_whitespace)
        && !path
            .split('/')
            .skip(1)
            .any(|part| part.is_empty() || part == "." || part == "..")
}

fn read_env(path: &str) -> Result<Vec<String>, Failure> {
    let fail = || Failure::new("docker.input_invalid", "env".to_owned());
    if !path_ok(path) {
        return Err(fail());
    }
    let meta = std::fs::symlink_metadata(path).map_err(|_| fail())?;
    if !meta.file_type().is_file() || meta.permissions().mode() & 0o777 != 0o600 {
        return Err(fail());
    }
    let text = std::fs::read_to_string(path).map_err(|_| fail())?;
    if text.contains('\0') {
        return Err(fail());
    }
    let mut pairs = Vec::new();
    let mut keys = BTreeSet::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(fail());
        };
        if !key_ok(key) || !keys.insert(key.to_owned()) {
            return Err(fail());
        }
        pairs.push(format!("{key}={value}"));
    }
    Ok(pairs)
}

fn key_ok(key: &str) -> bool {
    let mut bytes = key.bytes();
    matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn post(docker: &NodeSystem, url: &str) -> Result<(), Failure> {
    match docker.request("POST", url)? {
        Answer {
            status: 204 | 304, ..
        } => Ok(()),
        other => Err(unexpected(url, &other)),
    }
}

fn unsupported(name: &str, status: &str) -> Failure {
    Failure::new(
        "docker.container_state_unsupported",
        format!("{name} is {status}"),
    )
}

fn mount_invalid(target: &str, reason: &str) -> Failure {
    Failure::new("docker.mount_invalid", format!("{target}: {reason}"))
}

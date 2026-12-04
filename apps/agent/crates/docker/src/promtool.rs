//! Validate one staged Prometheus configuration with the promtool in a pinned local image.

use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED};
use crate::container::{immutable_id, invalid, system, target, unexpected};
use crate::create::path_ok;
use crate::image::reference_ok;
use crate::Failure;

const CONFIG_PATH: &str = "/etc/prometheus/prometheus.yml";
const POOL_RULES_PATH: &str = "/etc/prometheus/rules.yml";
const OWNER_LABEL: &str = "com.prometheus.validation.order";
const CLEANUP_SECONDS: u64 = 5;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    socket: Option<String>,
    name: String,
    image: String,
    path: String,
    rules_path: Option<String>,
    timeout_seconds: u64,
}

/// Run the image's fixed promtool command in an isolated container against one read-only file.
///
/// # Errors
///
/// Refuses invalid input, an unavailable pinned image, or a Docker failure.
/// A nonzero validator exit produces `docker.promtool_invalid_config`.
pub fn promtool_validate(input: &Value, operation: &str) -> Result<u32, Failure> {
    let input: Input =
        serde_json::from_value(input.clone()).map_err(|error| invalid(&error.to_string()))?;
    target(input.socket.as_deref(), &input.name, input.timeout_seconds)?;
    if input.timeout_seconds <= CLEANUP_SECONDS || !reference_ok(&input.image) {
        return Err(invalid("image or timeout_seconds"));
    }
    if !regular_file(&input.path)
        || input
            .rules_path
            .as_deref()
            .is_some_and(|path| !regular_file(path))
    {
        return Err(invalid("path must identify a regular file without links"));
    }
    let socket = input.socket.as_deref();
    let cleanup = system(socket, input.timeout_seconds);
    let docker = system(socket, input.timeout_seconds - CLEANUP_SECONDS);
    if let Some(abandoned) = owned_container(&docker, &input.name, operation)? {
        remove(&docker, &abandoned)?;
    }
    let id = match create(&docker, &input, operation) {
        Ok(id) => id,
        Err(error) => {
            if let Some(abandoned) = owned_container(&cleanup, &input.name, operation)? {
                remove(&cleanup, &abandoned)?;
            }
            return Err(error);
        }
    };
    let result = validate(&docker, &id);
    remove(&cleanup, &id)?;
    result.map(|()| 0)
}

fn regular_file(path: &str) -> bool {
    let source = Path::new(path);
    path_ok(path)
        && !path.chars().any(char::is_control)
        && source.canonicalize().as_deref().ok() == Some(source)
        && source
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
}

fn owned_container(
    docker: &NodeSystem,
    name: &str,
    operation: &str,
) -> Result<Option<String>, Failure> {
    let path = format!("/containers/{name}/json");
    match docker.request("GET", &path)? {
        Answer { status: 404, .. } => Ok(None),
        Answer { status: 200, body } => {
            let id = body["Id"].as_str().filter(|id| immutable_id(id));
            let named = body["Name"]
                .as_str()
                .and_then(|value| value.strip_prefix('/'))
                == Some(name);
            let owned = body["Config"]["Labels"][OWNER_LABEL].as_str() == Some(operation);
            match id {
                Some(id) if named && owned => Ok(Some(id.to_owned())),
                _ => Err(Failure::new(
                    "docker.promtool_name_in_use",
                    "validator name is in use",
                )),
            }
        }
        other => Err(unexpected(&path, &other)),
    }
}

fn remove(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    let remove = format!("/containers/{id}?v=true&force=true");
    match docker.request("DELETE", &remove)? {
        Answer {
            status: 204 | 404, ..
        } => Ok(()),
        other => Err(unexpected(&remove, &other)),
    }
}

fn create(docker: &NodeSystem, input: &Input, operation: &str) -> Result<String, Failure> {
    let url = format!("/containers/create?name={}", input.name);
    let mount = |source: &str, target: &str| {
        json!({
            "Type": "bind", "Source": source, "Target": target, "ReadOnly": true
        })
    };
    let mut mounts = vec![mount(&input.path, CONFIG_PATH)];
    if let Some(path) = &input.rules_path {
        mounts.push(mount(path, POOL_RULES_PATH));
    }
    let body = json!({
        "Image": input.image,
        "Entrypoint": ["/bin/promtool"],
        "Cmd": ["check", "config", CONFIG_PATH],
        "User": "65534:65534",
        "Healthcheck": {"Test": ["NONE"]},
        "Labels": {OWNER_LABEL: operation},
        "HostConfig": {
            "NetworkMode": "none",
            "ReadonlyRootfs": true,
            "LogConfig": {"Type": "none"},
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Mounts": mounts
        }
    });
    match docker.request_json("POST", &url, body.to_string().as_bytes())? {
        Answer { status: 201, body } => body["Id"]
            .as_str()
            .filter(|id| immutable_id(id))
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, "validator did not return a container ID")),
        other => Err(unexpected(&url, &other)),
    }
}

fn validate(docker: &NodeSystem, id: &str) -> Result<(), Failure> {
    let start = format!("/containers/{id}/start");
    let answer = docker.request("POST", &start)?;
    if answer.status != 204 {
        return Err(unexpected(&start, &answer));
    }
    let wait = format!("/containers/{id}/wait");
    let answer = docker.request("POST", &wait)?;
    if answer.status != 200 {
        return Err(unexpected(&wait, &answer));
    }
    if answer
        .body
        .pointer("/Error/Message")
        .and_then(Value::as_str)
        .is_some_and(|error| !error.is_empty())
    {
        return Err(Failure::new(
            API_FAILED,
            "Docker could not wait for the validator",
        ));
    }
    match answer.body["StatusCode"].as_i64() {
        Some(0) => Ok(()),
        Some(_) => Err(Failure::new(
            "docker.promtool_invalid_config",
            "validator exited unsuccessfully",
        )),
        None => Err(Failure::new(
            API_FAILED,
            "validator exit status was missing",
        )),
    }
}

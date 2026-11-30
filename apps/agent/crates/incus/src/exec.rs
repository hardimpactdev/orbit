//! One command run inside one instance through the Incus exec API (`POST /1.0/instances/<name>/exec`), for a caller that
//! reaches an Incus by its socket, such as an inner Incus under a `socket_root`. The caller names the fixed argv; the command
//! runs with an empty environment, no standard input and no terminal, and its recorded output is read and then deleted.

use std::time::Instant;

use serde_json::json;

use crate::api::{Answer, NodeSystem, API_FAILED};
use crate::{Failure, NAME};

/// How a command inside the instance ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Executed {
    /// The command's exit code.
    pub code: i64,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error.
    pub stderr: Vec<u8>,
}

/// The Incus behind `socket`, resolved under `socket_root` when it is given, finished by `deadline`.
fn server(socket_root: Option<&str>, socket: &str, deadline: Instant) -> Result<NodeSystem, Failure> {
    let server = NodeSystem::new(socket, deadline);
    match socket_root {
        Some(root) => server.in_root(root),
        None => Ok(server),
    }
}

fn names(project: &str, name: &str) -> Result<(), Failure> {
    if NAME.is_match(project) && NAME.is_match(name) {
        Ok(())
    } else {
        Err(Failure::new("incus.input_invalid", "project or instance name"))
    }
}

/// The instance's `status`, such as `Running`, or `None` when that Incus has no such instance.
///
/// # Errors
///
/// `incus.input_invalid` for a name outside the admitted shape, `incus.api_failed` or `incus.operation_timeout` for a request
/// that fails or answers late.
pub fn instance_status(socket_root: Option<&str>, socket: &str, project: &str, name: &str, deadline: Instant) -> Result<Option<String>, Failure> {
    names(project, name)?;
    let server = server(socket_root, socket, deadline)?;
    Ok(server.get(&format!("/1.0/instances/{name}?project={project}"))?.map(|(state, _)| state["status"].as_str().unwrap_or_default().to_owned()))
}

/// Runs `argv` inside the instance and answers how it ended, within `deadline`.
///
/// # Errors
///
/// As [`instance_status`]; also `incus.api_failed` for an exec that Incus refuses or an operation that fails, and
/// `incus.operation_timeout` for one still running at the deadline.
pub fn instance_exec(socket_root: Option<&str>, socket: &str, project: &str, name: &str, argv: &[String], deadline: Instant) -> Result<Executed, Failure> {
    names(project, name)?;
    let server = server(socket_root, socket, deadline)?;
    let path = format!("/1.0/instances/{name}/exec?project={project}");
    let body = json!({"command": argv, "environment": {}, "wait-for-websocket": false, "interactive": false, "record-output": true});
    let operation = match server.request("POST", &path, Some(&body))? {
        Answer::Async(operation) => operation,
        answer => return Err(Failure::new(API_FAILED, format!("POST {path}: {answer:?}"))),
    };
    let metadata = server.finished(&operation)?;
    let result = &metadata["metadata"];
    let code = result["return"].as_i64().ok_or_else(|| Failure::new(API_FAILED, format!("{operation}: no return code")))?;
    let output = |fd: &str| -> Result<Vec<u8>, Failure> {
        let Some(log) = result["output"][fd].as_str() else { return Ok(Vec::new()) };
        let log = log.split('?').next().unwrap_or_default();
        if !log.starts_with(&format!("/1.0/instances/{name}/logs/")) || log.contains(['\r', '\n', ' ']) {
            return Err(Failure::new(API_FAILED, format!("{operation}: an output path outside the instance's logs")));
        }
        let bytes = server.body(&format!("{log}?project={project}"));
        // The recorded output is the caller's alone: it is deleted once read, whatever the read answered.
        let _ = server.request("DELETE", &format!("{log}?project={project}"), None);
        bytes
    };
    Ok(Executed { code, stdout: output("1")?, stderr: output("2")? })
}


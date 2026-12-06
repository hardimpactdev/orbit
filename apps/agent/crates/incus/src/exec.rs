//! One command run inside one instance of an inner Incus through its exec API (`POST /1.0/instances/<name>/exec`), reached at a
//! socket under a Node folder (`socket_root`). The caller names the fixed argv; the command runs with an empty environment, no
//! standard input and no terminal. Its recorded output is read from the two log files Incus names after the operation, and
//! both are deleted again.
//!
//! The root is opened once, `O_PATH | O_NOFOLLOW`, and kept for every request of one [`Inner`]; the socket resolves under it
//! with `RESOLVE_IN_ROOT` and its own final link refused.

use std::fmt::Write as _;
use std::time::Instant;

use serde_json::json;

use crate::api::{Answer, NodeSystem, API_FAILED};
use crate::{Failure, NAME};

/// The longest path and path component a Linux file system admits.
const PATH_MAX: usize = 4096;
const NAME_MAX: usize = 255;
/// The longest project name Incus admits.
const PROJECT_MAX: usize = 64;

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

/// An inner Incus behind `socket` under the Node folder `socket_root`, its root opened once.
#[derive(Debug, Clone)]
pub struct Inner {
    server: NodeSystem,
}

/// Whether `path` is absolute in its one spelling: no empty, `.` or `..` component, each at most 255 bytes, at most 4096 in
/// all, no NUL.
#[must_use]
pub fn plain_path(path: &str) -> bool {
    path.len() <= PATH_MAX
        && !path.contains('\0')
        && path.strip_prefix('/').is_some_and(|rest| !rest.is_empty() && rest.split('/').all(|part| !part.is_empty() && part != "." && part != ".." && part.len() <= NAME_MAX))
}

/// A project name as one percent-encoded query value: every byte but the unreserved ones is encoded.
pub(crate) fn encoded(project: &str) -> String {
    project.bytes().fold(String::new(), |mut text, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            text.push(char::from(byte));
        } else {
            let _ = write!(text, "%{byte:02X}");
        }
        text
    })
}

pub(crate) fn names(project: &str, name: &str) -> Result<(), Failure> {
    if (1..=PROJECT_MAX).contains(&project.len()) && !project.contains('\0') && NAME.is_match(name) {
        Ok(())
    } else {
        Err(Failure::new("incus.input_invalid", "project or instance name"))
    }
}

impl Inner {
    /// Opens `socket_root` without following its final component, for requests to `socket` under it.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a path that is not plain, `incus.api_failed` for a root that does not open as a folder.
    pub fn open(socket_root: &str, socket: &str) -> Result<Self, Failure> {
        if !plain_path(socket_root) || !plain_path(socket) {
            return Err(Failure::new("incus.input_invalid", "socket_root or socket"));
        }
        Ok(Self { server: NodeSystem::new(socket, Instant::now()).in_root_nofollow(socket_root)? })
    }

    /// The instance's `status`, such as `Running`, or `None` when that Incus has no such instance.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a name outside the admitted shape, `incus.api_failed` or `incus.operation_timeout` for a
    /// request that fails or answers late.
    pub fn status(&self, project: &str, name: &str, deadline: Instant) -> Result<Option<String>, Failure> {
        names(project, name)?;
        let server = self.server.until(deadline);
        Ok(server.get(&format!("/1.0/instances/{name}?project={}", encoded(project)))?.map(|(state, _)| state["status"].as_str().unwrap_or_default().to_owned()))
    }

    /// Runs `argv` inside the instance and answers how it ended, within `deadline`. Both recorded output files, whose names
    /// Incus derives from the operation, are deleted whatever else failed; a deletion Incus does not confirm fails the call.
    ///
    /// # Errors
    ///
    /// As [`Inner::status`]; also `incus.api_failed` for an exec that Incus refuses, an operation that fails, output that
    /// Incus names other than after the operation, a failed read, or a deletion it does not confirm, and
    /// `incus.operation_timeout` for one still running at the deadline.
    pub fn exec(&self, project: &str, name: &str, argv: &[String], deadline: Instant) -> Result<Executed, Failure> {
        names(project, name)?;
        let server = self.server.until(deadline);
        let project = encoded(project);
        let path = format!("/1.0/instances/{name}/exec?project={project}");
        let body = json!({"command": argv, "environment": {}, "wait-for-websocket": false, "interactive": false, "record-output": true});
        let operation = match server.request("POST", &path, Some(&body))? {
            Answer::Async(operation) => operation,
            answer => return Err(Failure::new(API_FAILED, format!("POST {path}: {answer:?}"))),
        };
        let id = operation.trim_start_matches("/1.0/operations/").to_owned();
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-') {
            return Err(Failure::new(API_FAILED, format!("{operation}: an operation id outside its shape")));
        }
        // The two records this operation writes, and only these, are read and deleted.
        let logs = ["stdout", "stderr"].map(|stream| format!("/1.0/instances/{name}/logs/exec-output/exec_{id}.{stream}"));
        let finished = server.finished(&operation);
        let result = finished.map(|metadata| metadata["metadata"].clone());
        let named = result.as_ref().is_ok_and(|result| {
            ["1", "2"].iter().zip(&logs).all(|(fd, log)| result["output"][fd].as_str().is_some_and(|named| named.split('?').next() == Some(log.as_str())))
        });
        let read = |log: &str| if named { server.body(&format!("{log}?project={project}")) } else { Err(Failure::new(API_FAILED, format!("{operation}: output named other than after it"))) };
        let (stdout, stderr) = (read(&logs[0]), read(&logs[1]));
        let mut deleted = Ok(());
        for log in &logs {
            let path = format!("{log}?project={project}");
            let answer = server.request("DELETE", &path, None);
            if deleted.is_ok() && !matches!(answer, Ok(Answer::Sync(_))) {
                deleted = Err(Failure::new(API_FAILED, format!("DELETE {path}: {answer:?}")));
            }
        }
        let result = result?;
        let code = result["return"].as_i64().ok_or_else(|| Failure::new(API_FAILED, format!("{operation}: no return code")))?;
        let executed = Executed { code, stdout: stdout?, stderr: stderr? };
        deleted?;
        Ok(executed)
    }
}

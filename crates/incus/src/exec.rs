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

/// An Incus reached at one socket: the node's own ([`Inner::node`]), or an inner one behind `socket` under the node folder
/// `socket_root`, its root opened once ([`Inner::open`]).
#[derive(Debug, Clone)]
pub struct Inner {
    server: NodeSystem,
}

/// How [`Inner::exec_as`] runs a command besides its argv: the folder it starts in, the numeric user and group it runs as,
/// and its whole environment. The default is Incus's own: root, the instance's default folder, an empty environment.
#[derive(Debug, Clone, Copy, Default)]
pub struct Session<'a> {
    /// The absolute folder the command starts in.
    pub cwd: Option<&'a str>,
    /// The numeric user inside the instance.
    pub uid: Option<u32>,
    /// The numeric group inside the instance.
    pub gid: Option<u32>,
    /// Every variable the command gets, as name and value.
    pub environment: &'a [(&'a str, &'a str)],
}

/// Whether `path` is absolute in its one spelling: no empty, `.` or `..` component, each at most 255 bytes, at most 4096 in
/// all, no NUL.
#[must_use]
pub fn plain_path(path: &str) -> bool {
    path.len() <= PATH_MAX
        && !path.contains('\0')
        && path.strip_prefix('/').is_some_and(|rest| {
            !rest.is_empty()
                && rest.split('/').all(|part| {
                    !part.is_empty() && part != "." && part != ".." && part.len() <= NAME_MAX
                })
        })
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
    if (1..=PROJECT_MAX).contains(&project.len()) && !project.contains('\0') && NAME.is_match(name)
    {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.input_invalid",
            "project or instance name",
        ))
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
        Ok(Self {
            server: NodeSystem::new(socket, Instant::now()).in_root_nofollow(socket_root)?,
        })
    }

    /// The node's own Incus at `socket`, or at [`crate::DEFAULT_SOCKET`] when it names none.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a socket path that is not plain.
    pub fn node(socket: Option<&str>) -> Result<Self, Failure> {
        let socket = socket.unwrap_or(crate::DEFAULT_SOCKET);
        if !plain_path(socket) {
            return Err(Failure::new("incus.input_invalid", "socket"));
        }
        Ok(Self {
            server: NodeSystem::new(socket, Instant::now()),
        })
    }

    /// The first IPv4 address of `interface` in the running instance's state, or `None` while it has none.
    ///
    /// # Errors
    ///
    /// As [`Inner::status`]; also `incus.instance_missing` for an instance that Incus does not hold.
    pub fn address(
        &self,
        project: &str,
        name: &str,
        interface: &str,
        deadline: Instant,
    ) -> Result<Option<String>, Failure> {
        names(project, name)?;
        let server = self.server.until(deadline);
        let path = format!("/1.0/instances/{name}/state?project={}", encoded(project));
        let (state, _) = server
            .get(&path)?
            .ok_or_else(|| Failure::new("incus.instance_missing", path.clone()))?;
        Ok(state["network"][interface]["addresses"]
            .as_array()
            .and_then(|all| all.iter().find(|address| address["family"] == "inet"))
            .and_then(|address| address["address"].as_str())
            .map(str::to_owned))
    }

    /// The `ipv4.address` of the managed network `name` in the `default` project, such as `10.253.0.1/24`, or `None` when
    /// Incus holds no such network or it has no IPv4 address.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a name outside the admitted shape, `incus.api_failed` or `incus.operation_timeout` for a
    /// request that fails or answers late.
    pub fn network_address(
        &self,
        name: &str,
        deadline: Instant,
    ) -> Result<Option<String>, Failure> {
        if !NAME.is_match(name) {
            return Err(Failure::new("incus.input_invalid", "network name"));
        }
        let server = self.server.until(deadline);
        Ok(server
            .get(&format!("/1.0/networks/{name}?project=default"))?
            .and_then(|(network, _)| {
                network["config"]["ipv4.address"]
                    .as_str()
                    .filter(|address| !address.is_empty() && *address != "none")
                    .map(str::to_owned)
            }))
    }

    /// The instance's `status`, such as `Running`, or `None` when that Incus has no such instance.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a name outside the admitted shape, `incus.api_failed` or `incus.operation_timeout` for a
    /// request that fails or answers late.
    pub fn status(
        &self,
        project: &str,
        name: &str,
        deadline: Instant,
    ) -> Result<Option<String>, Failure> {
        names(project, name)?;
        let server = self.server.until(deadline);
        Ok(server
            .get(&format!(
                "/1.0/instances/{name}?project={}",
                encoded(project)
            ))?
            .map(|(state, _)| state["status"].as_str().unwrap_or_default().to_owned()))
    }

    /// The entry names in folder `path` inside a running or stopped instance, or `None` when `path` does not exist.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name or path; `incus.api_failed` if `path` is not a folder or Incus refuses the
    /// read; `incus.operation_timeout` past the deadline.
    pub fn list_dir(
        &self,
        project: &str,
        name: &str,
        path: &str,
        deadline: Instant,
    ) -> Result<Option<Vec<String>>, Failure> {
        names(project, name)?;
        if path != "/" && !plain_path(path) {
            return Err(Failure::new("incus.input_invalid", "directory path"));
        }
        let server = self.server.until(deadline);
        let url = format!(
            "/1.0/instances/{name}/files?project={}&path={}",
            encoded(project),
            encoded(path)
        );
        let Some((metadata, _)) = server.get(&url)? else {
            return Ok(None);
        };
        let items = metadata.as_array().ok_or_else(|| {
            Failure::new(API_FAILED, format!("GET {url}: {path} is not a directory"))
        })?;
        items
            .iter()
            .map(|entry| {
                entry.as_str().map(str::to_owned).ok_or_else(|| {
                    Failure::new(API_FAILED, format!("GET {url}: non-string directory entry"))
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// Deletes a file or symbolic link at `path` inside a running or stopped instance without following a final link.
    /// Answers whether an entry was removed (`false` when `path` was already absent).
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for an invalid name or path; `incus.api_failed` or `incus.operation_timeout` when Incus refuses
    /// or answers late.
    pub fn delete_file(
        &self,
        project: &str,
        name: &str,
        path: &str,
        deadline: Instant,
    ) -> Result<bool, Failure> {
        names(project, name)?;
        if !plain_path(path) {
            return Err(Failure::new("incus.input_invalid", "file path"));
        }
        let server = self.server.until(deadline);
        let url = format!(
            "/1.0/instances/{name}/files?project={}&path={}",
            encoded(project),
            encoded(path)
        );
        match server.request("DELETE", &url, None)? {
            Answer::Sync(_) => Ok(true),
            Answer::Error(404, _) => Ok(false),
            answer => Err(Failure::new(
                API_FAILED,
                format!("DELETE {url}: {answer:?}"),
            )),
        }
    }

    /// Runs `argv` inside the instance and answers how it ended, within `deadline`. Both recorded output files, whose names
    /// Incus derives from the operation, are deleted whatever else failed; a deletion Incus does not confirm fails the call.
    ///
    /// # Errors
    ///
    /// As [`Inner::status`]; also `incus.api_failed` for an exec that Incus refuses, an operation that fails, output that
    /// Incus names other than after the operation, a failed read, or a deletion it does not confirm, and
    /// `incus.operation_timeout` for one still running at the deadline.
    pub fn exec(
        &self,
        project: &str,
        name: &str,
        argv: &[String],
        deadline: Instant,
    ) -> Result<Executed, Failure> {
        self.exec_as(project, name, argv, &Session::default(), deadline)
    }

    /// [`Inner::exec`], run as `session` says: in its folder, as its user and group, with its environment and no other.
    ///
    /// # Errors
    ///
    /// As [`Inner::exec`]; also `incus.input_invalid` for a folder that is not a plain absolute path or a variable whose name
    /// is empty or holds `=`.
    pub fn exec_as(
        &self,
        project: &str,
        name: &str,
        argv: &[String],
        session: &Session<'_>,
        deadline: Instant,
    ) -> Result<Executed, Failure> {
        names(project, name)?;
        if session.cwd.is_some_and(|cwd| !plain_path(cwd))
            || session.environment.iter().any(|(key, value)| {
                key.is_empty() || key.contains(['=', '\0']) || value.contains('\0')
            })
        {
            return Err(Failure::new("incus.input_invalid", "cwd or environment"));
        }
        let server = self.server.until(deadline);
        let project = encoded(project);
        let path = format!("/1.0/instances/{name}/exec?project={project}");
        let environment: serde_json::Map<String, serde_json::Value> = session
            .environment
            .iter()
            .map(|(key, value)| ((*key).to_owned(), json!(value)))
            .collect();
        let mut body = json!({"command": argv, "environment": environment, "wait-for-websocket": false, "interactive": false, "record-output": true});
        if let Some(cwd) = session.cwd {
            body["cwd"] = json!(cwd);
        }
        if let Some(uid) = session.uid {
            body["user"] = json!(uid);
        }
        if let Some(gid) = session.gid {
            body["group"] = json!(gid);
        }
        let operation = match server.request("POST", &path, Some(&body))? {
            Answer::Async(operation) => operation,
            answer => return Err(Failure::new(API_FAILED, format!("POST {path}: {answer:?}"))),
        };
        let id = operation.trim_start_matches("/1.0/operations/").to_owned();
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            return Err(Failure::new(
                API_FAILED,
                format!("{operation}: an operation id outside its shape"),
            ));
        }
        // The two records this operation writes, and only these, are read and deleted.
        let logs = ["stdout", "stderr"]
            .map(|stream| format!("/1.0/instances/{name}/logs/exec-output/exec_{id}.{stream}"));
        let finished = server.finished(&operation);
        let result = finished.map(|metadata| metadata["metadata"].clone());
        let named = result.as_ref().is_ok_and(|result| {
            ["1", "2"].iter().zip(&logs).all(|(fd, log)| {
                result["output"][fd]
                    .as_str()
                    .is_some_and(|named| named.split('?').next() == Some(log.as_str()))
            })
        });
        let read = |log: &str| {
            if named {
                server.body(&format!("{log}?project={project}"))
            } else {
                Err(Failure::new(
                    API_FAILED,
                    format!("{operation}: output named other than after it"),
                ))
            }
        };
        let (stdout, stderr) = (read(&logs[0]), read(&logs[1]));
        let mut deleted = Ok(());
        for log in &logs {
            let path = format!("{log}?project={project}");
            let answer = server.request("DELETE", &path, None);
            if deleted.is_ok() && !matches!(answer, Ok(Answer::Sync(_))) {
                deleted = Err(Failure::new(
                    API_FAILED,
                    format!("DELETE {path}: {answer:?}"),
                ));
            }
        }
        let result = result?;
        let code = result["return"]
            .as_i64()
            .ok_or_else(|| Failure::new(API_FAILED, format!("{operation}: no return code")))?;
        let executed = Executed {
            code,
            stdout: stdout?,
            stderr: stderr?,
        };
        deleted?;
        Ok(executed)
    }
}

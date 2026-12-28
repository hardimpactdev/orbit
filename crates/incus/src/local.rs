//! The Node's own Incus, for reads and for one command run inside one of its containers through the exec API with websockets
//! (`wait-for-websocket: true`, `record-output: false`).
//!
//! The command's standard output and standard error travel only over their websockets into memory here. Nothing it prints,
//! such as a session token, is written to a file on the Node, as `record-output` would write it under the instance's log
//! folder. Standard input, when given, goes over its own websocket, followed by the end-of-input barrier (an empty text
//! message). The time limit is the caller's deadline: a command still running then is killed with signal 9 through the
//! control websocket.
//!
//! A websocket's secret never reaches an error detail.

use std::io::{self, BufRead, ErrorKind, Read};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use tungstenite::{Message, WebSocket};

use crate::api::{Answer, NodeSystem, WaitError, API_FAILED, TIMEOUT};
use crate::exec::{encoded, names, Executed};
use crate::kept::{control_header, zfs_header, KeptSnapshot};
use crate::{Failure, DEFAULT_SOCKET};

/// The Node's own Incus, behind its default socket or the one a test names.
#[derive(Debug, Clone)]
pub struct Local {
    pub(crate) server: NodeSystem,
}

/// One command for [`Local::exec`]: its fixed argv, the numeric account and folder it runs with in the instance, what goes to
/// its standard input, and the most bytes each of its two outputs may hold.
#[derive(Debug, Clone, Copy)]
pub struct LocalCommand<'a> {
    /// The argv, the program first.
    pub argv: &'a [String],
    /// The instance's numeric user and group.
    pub uid: u32,
    /// The instance's numeric group.
    pub gid: u32,
    /// The working folder in the instance.
    pub cwd: &'a str,
    /// What the command reads, or `None` for an empty standard input.
    pub stdin: Option<&'a [u8]>,
    /// The most bytes standard output or standard error may hold; more fails the call and kills the command.
    pub max_output: usize,
}

type ReadOutput = Box<dyn FnOnce(&mut dyn BufRead) -> io::Result<Vec<u8>> + Send>;

/// Why [`Local::exec_read_cancellable`] has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecFailure {
    /// What failed.
    pub failure: Failure,
    /// The exec's operation when the command may have got its input, and so may have run or still run. None when it
    /// never did.
    pub operation: Option<String>,
}

/// The readers of an exec's standard output and standard error; without one an output is read whole.
#[derive(Default)]
struct Readers {
    stdout: Option<ReadOutput>,
    stderr: Option<ReadOutput>,
}

/// Cancels a streaming exec, including one blocked waiting for output.
#[derive(Debug, Default)]
pub struct OutputCancel(Mutex<OutputState>);

#[derive(Debug, Default)]
struct OutputState {
    cancelled: bool,
    sockets: Vec<UnixStream>,
}

impl OutputCancel {
    /// Interrupts the reader. Its owner then kills the exec over the control socket.
    pub fn cancel(&self) {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.cancelled = true;
        for socket in state.sockets.drain(..) {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cancelled
    }

    fn attach(&self, socket: &UnixStream) -> io::Result<()> {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.cancelled {
            return Err(io::Error::other("exec was cancelled"));
        }
        state.sockets.push(socket.try_clone()?);
        Ok(())
    }
}

struct StopExec<'a> {
    control: &'a mut WebSocket<UnixStream>,
    stderr: UnixStream,
}

impl Drop for StopExec<'_> {
    fn drop(&mut self) {
        kill(self.control);
        let _ = self.stderr.shutdown(Shutdown::Both);
    }
}

struct Connected {
    operation: String,
    control: WebSocket<UnixStream>,
    stdin: WebSocket<UnixStream>,
    stdout: WebSocket<UnixStream>,
    stderr: WebSocket<UnixStream>,
}

impl Default for Local {
    fn default() -> Self {
        Self::at(DEFAULT_SOCKET)
    }
}

impl Local {
    /// The Incus behind `socket`.
    #[must_use]
    pub fn at(socket: &str) -> Self {
        Self {
            server: NodeSystem::new(socket, Instant::now()),
        }
    }

    /// Deletes a stopped instance and waits for Incus to finish. Absence is success.
    ///
    /// # Errors
    /// Returns an error for invalid names or if Incus refuses or cannot finish the deletion.
    pub fn delete_instance(
        &self,
        project: &str,
        instance: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        names(project, instance)?;
        let path = format!("/1.0/instances/{instance}?project={}", encoded(project));
        let server = self.server.until(deadline);
        match server.request("DELETE", &path, None)? {
            Answer::Sync(_) | Answer::Error(404, _) => Ok(()),
            Answer::Async(operation) => server.wait(&operation),
            Answer::Error(status, _) => Err(Failure::new(
                API_FAILED,
                format!("DELETE {path}: HTTP {status}"),
            )),
        }
    }

    /// Lists instance names in one project without fetching each instance's configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the project name is invalid or Incus cannot list its instances.
    pub fn instance_names(&self, project: &str, deadline: Instant) -> Result<Vec<String>, Failure> {
        crate::resources(&[project])?;
        let project = encoded(project);
        let path = format!("/1.0/instances?project={project}");
        let listed: Vec<String> = self.query(&path, deadline)?;
        let suffix = format!("?project={project}");
        Ok(listed
            .iter()
            .filter_map(|entry| {
                let name = entry.strip_prefix("/1.0/instances/")?;
                let name = name.strip_suffix(&suffix).unwrap_or(name);
                (!name.is_empty() && !name.contains(['/', '?'])).then(|| name.to_owned())
            })
            .collect())
    }

    /// `GET <path>`: the metadata of a sync answer, as `incus query <path>` prints it.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a path outside `/1.0`, `incus.api_failed` for any other answer, `incus.operation_timeout`
    /// past the deadline.
    pub fn query<T: DeserializeOwned>(&self, path: &str, deadline: Instant) -> Result<T, Failure> {
        query_path(path)?;
        match self.server.until(deadline).request("GET", path, None)? {
            Answer::Sync(metadata) => decode(path, metadata),
            answer => Err(Failure::new(API_FAILED, format!("GET {path}: {answer:?}"))),
        }
    }

    /// `GET <path>`: `Ok(Some(metadata))` on a sync answer, `Ok(None)` only when Incus answers
    /// HTTP 404 (not found), and `Err` on any other API, transport, or timeout failure.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a path outside `/1.0`, `incus.api_failed` for any non-404 error
    /// answer, `incus.operation_timeout` past the deadline.
    pub fn query_optional<T: DeserializeOwned>(
        &self,
        path: &str,
        deadline: Instant,
    ) -> Result<Option<T>, Failure> {
        query_path(path)?;
        match self.server.until(deadline).request("GET", path, None)? {
            Answer::Sync(metadata) => decode(path, metadata).map(Some),
            Answer::Error(404, _) => Ok(None),
            answer => Err(Failure::new(API_FAILED, format!("GET {path}: {answer:?}"))),
        }
    }

    /// `GET <path>`: the metadata and `ETag` of a sync answer, `None` only when Incus answers HTTP 404.
    ///
    /// # Errors
    ///
    /// As [`Local::query_optional`].
    pub fn query_tagged<T: DeserializeOwned>(
        &self,
        path: &str,
        deadline: Instant,
    ) -> Result<Option<(T, Option<String>)>, Failure> {
        query_path(path)?;
        self.server
            .until(deadline)
            .get(path)?
            .map(|(metadata, etag)| decode(path, metadata).map(|metadata| (metadata, etag)))
            .transpose()
    }

    /// Sends one change (`PUT`, `POST` or `DELETE`) to `path`, under `if_match` when given (the `ETag` of the read it
    /// replaces), and, when Incus runs it in the background, waits for its operation within `deadline`.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a path outside `/1.0` or another method, `incus.api_failed` for an answer that is not a
    /// success, `incus.operation_timeout` past the deadline.
    pub fn change<T: Serialize>(
        &self,
        method: &str,
        path: &str,
        body: Option<&T>,
        if_match: Option<&str>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        if !matches!(method, "PUT" | "POST" | "DELETE")
            || !path.starts_with("/1.0/")
            || path.contains(|c: char| c.is_whitespace() || c.is_control() || c == '#')
        {
            return Err(Failure::new("incus.input_invalid", "a change outside /1.0"));
        }
        let body = body
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| Failure::new("incus.input_invalid", "cannot encode Incus request body"))?;
        self.server
            .until(deadline)
            .change(method, path, body.as_ref(), if_match)
    }

    /// Runs `command` inside the instance `name` of `project` and answers how it ended, within `deadline`.
    ///
    /// # Errors
    ///
    /// `incus.input_invalid` for a name outside the admitted shape or an empty argv; `incus.api_failed` for an exec Incus
    /// refuses, a websocket that does not open or fails, or output over `max_output`; `incus.operation_timeout` for a command
    /// still running at the deadline, which is then killed.
    pub fn exec(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
    ) -> Result<Executed, Failure> {
        self.exec_with(project, name, command, deadline, None, Readers::default())
    }

    /// Runs an exec and streams stdout through a bounded reader. When the reader returns before
    /// EOF, Incus stops the command and this returns the captured output with exit code zero.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot be started, the reader fails, or the deadline
    /// expires. Stderr remains bounded by the command's output limit.
    pub fn exec_read_stdout(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
        read: impl FnOnce(&mut dyn BufRead) -> io::Result<Vec<u8>> + Send + 'static,
    ) -> Result<Executed, Failure> {
        let readers = Readers {
            stdout: Some(Box::new(read)),
            stderr: None,
        };
        self.exec_with(project, name, command, deadline, None, readers)
    }

    /// Streams stdout like [`Self::exec_read_stdout`] with an interruptible output read.
    ///
    /// # Errors
    /// Returns an error for the same failures as [`Self::exec_read_stdout`] or when cancelled.
    pub fn exec_read_stdout_cancellable(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
        cancel: &OutputCancel,
        read: impl FnOnce(&mut dyn BufRead) -> io::Result<Vec<u8>> + Send + 'static,
    ) -> Result<Executed, Failure> {
        self.exec_with(
            project,
            name,
            command,
            deadline,
            Some(cancel),
            Readers {
                stdout: Some(Box::new(read)),
                stderr: None,
            },
        )
    }

    /// Runs an exec whose two outputs each go through `read` until they end, so a command with more output than
    /// `command.max_output` runs on when `read` keeps only a part of it. Incus has `launch` to connect the command, which
    /// then has `limit` to end.
    ///
    /// # Errors
    /// Returns an error for the same failures as [`Self::exec_read_stdout`] or when cancelled. It tells a command that
    /// never got its input from one that may have run ([`ExecFailure::operation`]).
    pub fn exec_read_cancellable(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        (launch, limit): (Duration, Duration),
        cancel: &OutputCancel,
        read: impl FnOnce(&mut dyn BufRead) -> io::Result<Vec<u8>> + Clone + Send + 'static,
    ) -> Result<Executed, ExecFailure> {
        let readers = Readers {
            stdout: Some(Box::new(read.clone())),
            stderr: Some(Box::new(read)),
        };
        let connected = self
            .connect_exec(project, name, command, Instant::now() + launch)
            .map_err(|failure| ExecFailure {
                failure,
                operation: None,
            })?;
        let operation = connected.operation.clone();
        let deadline = Instant::now() + limit;
        self.run_connected(connected, command, deadline, Some(cancel), readers)
            .map_err(|failure| ExecFailure {
                failure,
                operation: Some(operation),
            })
    }

    /// Whether the exec `operation` ended by `deadline`: Incus then starts nothing more for it. What the command itself
    /// started can still run.
    #[must_use]
    pub fn exec_ended(&self, operation: &str, deadline: Instant) -> bool {
        match self.server.until(deadline).wait_result(operation) {
            Ok(_) | Err(WaitError::Operation(_)) => true,
            Err(WaitError::Response(failure)) => failure.code == crate::OPERATION_GONE,
            Err(WaitError::Transport(_)) => false,
        }
    }

    fn exec_with(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
        cancel: Option<&OutputCancel>,
        readers: Readers,
    ) -> Result<Executed, Failure> {
        if cancel.is_some_and(OutputCancel::is_cancelled) {
            return Err(output_error(&io::Error::other("exec was cancelled")));
        }
        let connected = self.connect_exec(project, name, command, deadline)?;
        self.run_connected(connected, command, deadline, cancel, readers)
    }

    /// Feeds a connected command and reads it to its end.
    fn run_connected(
        &self,
        connected: Connected,
        command: &LocalCommand<'_>,
        deadline: Instant,
        cancel: Option<&OutputCancel>,
        readers: Readers,
    ) -> Result<Executed, Failure> {
        let Connected {
            operation,
            mut control,
            stdin,
            stdout,
            stderr,
        } = connected;
        if let Err(error) = cancel.map_or(Ok(()), |cancel| {
            cancel.attach(stdout.get_ref())?;
            cancel.attach(stderr.get_ref())
        }) {
            kill(&mut control);
            return Err(output_error(&error));
        }
        let max = command.max_output;
        // Each reader reports once; the first failure kills the command at once, and a reader still blocked ends by the deadline.
        let (sender, results) = std::sync::mpsc::channel();
        let stdout_sender = sender.clone();
        std::thread::spawn(move || {
            let _ = stdout_sender.send((1, read_output(stdout, max, deadline, readers.stdout)));
        });
        std::thread::spawn(move || {
            let _ = sender.send((2, read_output(stderr, max, deadline, readers.stderr)));
        });
        if let Err(failure) = feed(stdin, command.stdin, deadline) {
            kill(&mut control);
            return Err(failure);
        }
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        for _ in 0..2 {
            let result = results.recv();
            if cancel.is_some_and(OutputCancel::is_cancelled) {
                kill(&mut control);
                return Err(output_error(&io::Error::other("exec was cancelled")));
            }
            match result {
                Ok((1, Ok((bytes, false)))) => {
                    kill(&mut control);
                    return Ok(Executed {
                        code: 0,
                        stdout: bytes,
                        stderr,
                    });
                }
                Ok((1, Ok((bytes, true)))) => stdout = bytes,
                Ok((_, Ok((bytes, _)))) => stderr = bytes,
                Ok((_, Err(failure))) => {
                    kill(&mut control);
                    return Err(failure);
                }
                Err(_) => {
                    kill(&mut control);
                    return Err(Failure::new(
                        API_FAILED,
                        "an output reader ended without an answer",
                    ));
                }
            }
        }
        let finished = self.server.until(deadline).finished(&operation);
        let _ = control.close(None);
        let _ = control.flush();
        let code = finished?["metadata"]["return"]
            .as_i64()
            .ok_or_else(|| Failure::new(API_FAILED, format!("{operation}: no return code")))?;
        Ok(Executed {
            code,
            stdout,
            stderr,
        })
    }

    /// Reads an exec's stdout as it arrives. Commands are stopped when the consumer returns.
    /// Stderr is discarded and neither stream is recorded by Incus.
    ///
    /// # Errors
    /// Returns an error when the command cannot connect or its output cannot be read.
    pub fn exec_stdout<T>(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
        cancel: Option<&OutputCancel>,
        read: impl FnOnce(&mut dyn BufRead) -> io::Result<T>,
    ) -> Result<T, Failure> {
        let Connected {
            mut control,
            stdin,
            stdout,
            stderr,
            ..
        } = self.connect_exec(project, name, command, deadline)?;
        let setup = (|| {
            feed(stdin, command.stdin, deadline)?;
            if let Some(cancel) = cancel {
                cancel
                    .attach(stdout.get_ref())
                    .map_err(|error| output_error(&error))?;
                for socket in [&stdout, &stderr] {
                    socket
                        .get_ref()
                        .set_read_timeout(None)
                        .map_err(|error| output_error(&error))?;
                }
            }
            stderr
                .get_ref()
                .try_clone()
                .map_err(|error| output_error(&error))
        })();
        let discard = match setup {
            Ok(discard) => discard,
            Err(error) => {
                kill(&mut control);
                return Err(error);
            }
        };
        std::thread::scope(|scope| {
            // Drain stderr so it cannot block stdout. Do not retain potentially sensitive output.
            let read_deadline = cancel.is_none().then_some(deadline);
            let mut reader = Output::new(stdout, read_deadline);
            let _stop = StopExec {
                control: &mut control,
                stderr: discard,
            };
            scope.spawn(move || {
                let _ = io::copy(&mut Output::new(stderr, read_deadline), &mut io::sink());
            });
            read(&mut reader).map_err(|error| output_error(&error))
        })
    }

    fn connect_exec(
        &self,
        project: &str,
        name: &str,
        command: &LocalCommand<'_>,
        deadline: Instant,
    ) -> Result<Connected, Failure> {
        names(project, name)?;
        if command.argv.is_empty() || command.cwd.is_empty() {
            return Err(Failure::new("incus.input_invalid", "argv or cwd"));
        }
        let server = self.server.until(deadline);
        let path = format!("/1.0/instances/{name}/exec?project={}", encoded(project));
        let body = json!({
            "command": command.argv, "environment": {}, "wait-for-websocket": true, "interactive": false,
            "record-output": false, "user": command.uid, "group": command.gid, "cwd": command.cwd,
        });
        // The websocket secrets come only in this answer: a later read of the operation leaves them out.
        let (code, envelope) = server.envelope("POST", &path, Some(&body))?;
        let operation = envelope["operation"]
            .as_str()
            .filter(|_| (200..300).contains(&code) && envelope["type"] == "async")
            .ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    format!(
                        "POST {path}: HTTP {code} {}",
                        envelope["error"].as_str().unwrap_or("not an async answer")
                    ),
                )
            })?
            .to_owned();
        let id = operation
            .strip_prefix("/1.0/operations/")
            .unwrap_or_default();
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
        let fds = envelope["metadata"]["metadata"]["fds"].clone();
        let open = |fd: &str| {
            let secret = fds[fd]
                .as_str()
                .filter(|secret| {
                    !secret.is_empty() && secret.bytes().all(|byte| byte.is_ascii_alphanumeric())
                })
                .ok_or_else(|| {
                    Failure::new(
                        API_FAILED,
                        format!("{operation}: no secret for websocket {fd}"),
                    )
                })?;
            websocket(&server, &operation, fd, secret)
        };
        // Incus starts the command once every websocket is connected; the control one first, as its client does.
        let mut control = open("control")?;
        let opened = (|| Ok::<_, Failure>((open("0")?, open("1")?, open("2")?)))();
        let (stdin, stdout, stderr) = match opened {
            Ok(sockets) => sockets,
            Err(failure) => {
                kill(&mut control);
                return Err(failure);
            }
        };
        Ok(Connected {
            operation,
            control,
            stdin,
            stdout,
            stderr,
        })
    }
}

fn query_path(path: &str) -> Result<(), Failure> {
    if !(path == "/1.0" || path.starts_with("/1.0/") || path.starts_with("/1.0?"))
        || path.contains(|c: char| c.is_whitespace() || c.is_control() || c == '#')
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "a query path outside /1.0",
        ));
    }
    Ok(())
}

fn decode<T: DeserializeOwned>(path: &str, metadata: Value) -> Result<T, Failure> {
    serde_json::from_value(metadata)
        .map_err(|_| Failure::new(API_FAILED, format!("GET {path}: unexpected metadata")))
}

/// Opens the websocket `fd` of `operation`, its reads and writes bounded by the server's deadline.
fn websocket(
    server: &NodeSystem,
    operation: &str,
    fd: &str,
    secret: &str,
) -> Result<WebSocket<UnixStream>, Failure> {
    let failed =
        |detail: String| Failure::new(API_FAILED, format!("{operation} websocket {fd}: {detail}"));
    let stream = server.stream().map_err(|error| {
        let code = if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            TIMEOUT
        } else {
            API_FAILED
        };
        Failure::new(code, format!("{operation} websocket {fd}: {error}"))
    })?;
    let left = server.remaining().ok_or_else(|| {
        Failure::new(
            TIMEOUT,
            format!("{operation} websocket {fd}: past the deadline"),
        )
    })?;
    stream
        .set_read_timeout(Some(left))
        .map_err(|error| failed(error.to_string()))?;
    stream
        .set_write_timeout(Some(left))
        .map_err(|error| failed(error.to_string()))?;
    let url = format!("ws://incus{operation}/websocket?secret={secret}");
    // The stream reads within the deadline, so a handshake Incus has not answered by then stops as interrupted.
    let (socket, _) =
        tungstenite::client::client(url.as_str(), stream).map_err(|error| match error {
            tungstenite::HandshakeError::Interrupted(_) => Failure::new(
                TIMEOUT,
                format!("{operation} websocket {fd}: the handshake did not finish by the deadline"),
            ),
            tungstenite::HandshakeError::Failure(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Failure::new(
                    TIMEOUT,
                    format!(
                        "{operation} websocket {fd}: the handshake did not finish by the deadline"
                    ),
                )
            }
            tungstenite::HandshakeError::Failure(error) => {
                failed(scrub(&error.to_string(), secret))
            }
        })?;
    Ok(socket)
}

fn scrub(text: &str, secret: &str) -> String {
    text.replace(secret, "<secret>")
}

/// A buffered view of the binary messages in one exec websocket.
struct Output {
    socket: WebSocket<UnixStream>,
    deadline: Option<Instant>,
    chunk: io::Cursor<tungstenite::Bytes>,
    eof: bool,
}

impl Output {
    fn new(socket: WebSocket<UnixStream>, deadline: Option<Instant>) -> Self {
        Self {
            socket,
            deadline,
            chunk: io::Cursor::default(),
            eof: false,
        }
    }
}

impl Read for Output {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let read = self.fill_buf()?.read(buf)?;
        self.consume(read);
        Ok(read)
    }
}

impl BufRead for Output {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while !self.eof && self.chunk.fill_buf()?.is_empty() {
            if let Some(deadline) = self.deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::from(ErrorKind::TimedOut));
                }
                self.socket.get_ref().set_read_timeout(Some(left))?;
            }
            match self.socket.read() {
                Ok(Message::Binary(data)) => self.chunk = io::Cursor::new(data),
                Ok(Message::Text(_) | Message::Close(_))
                | Err(
                    tungstenite::Error::ConnectionClosed
                    | tungstenite::Error::AlreadyClosed
                    | tungstenite::Error::Protocol(
                        tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                    ),
                ) => self.eof = true,
                Ok(_) => {}
                Err(tungstenite::Error::Io(error)) => return Err(error),
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        self.chunk.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.chunk.consume(amount);
    }
}

fn read_output(
    socket: WebSocket<UnixStream>,
    max: usize,
    deadline: Instant,
    read: Option<ReadOutput>,
) -> Result<(Vec<u8>, bool), Failure> {
    let mut output = Output::new(socket, Some(deadline));
    let bytes = if let Some(read) = read {
        read(&mut output)
    } else {
        let mut bytes = Vec::new();
        let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
        output
            .by_ref()
            .take(limit)
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    }
    .map_err(|error| output_error(&error))?;
    if bytes.len() > max {
        return Err(Failure::new(
            API_FAILED,
            format!("an output over {max} bytes"),
        ));
    }
    if output.eof {
        let _ = output.socket.close(None);
        let _ = output.socket.flush();
    }
    Ok((bytes, output.eof))
}

fn output_error(error: &io::Error) -> Failure {
    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
        Failure::new(TIMEOUT, "the command still ran at the deadline")
    } else {
        Failure::new(API_FAILED, format!("an output websocket: {error}"))
    }
}

/// Sends standard input, then the end-of-input barrier, and closes its websocket.
fn feed(
    mut socket: WebSocket<UnixStream>,
    input: Option<&[u8]>,
    deadline: Instant,
) -> Result<(), Failure> {
    let failed = |error: tungstenite::Error| match error {
        tungstenite::Error::Io(error)
            if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
        {
            Failure::new(TIMEOUT, "standard input was not taken before the deadline")
        }
        error => Failure::new(API_FAILED, format!("the input websocket: {error}")),
    };
    let left = deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| Failure::new(TIMEOUT, "past the deadline"))?;
    socket
        .get_mut()
        .set_write_timeout(Some(left))
        .map_err(|error| Failure::new(API_FAILED, error.to_string()))?;
    if let Some(input) = input.filter(|input| !input.is_empty()) {
        socket
            .send(Message::binary(input.to_vec()))
            .map_err(failed)?;
    }
    socket.send(Message::text("")).map_err(failed)?;
    let _ = socket.close(None);
    let _ = socket.flush();
    Ok(())
}

/// Kills the command with signal 9 through the control websocket; a failure here is the caller's failure already.
fn kill(control: &mut WebSocket<UnixStream>) {
    let _ = control.send(Message::text(
        json!({"command": "signal", "signal": 9}).to_string(),
    ));
    let _ = control.close(None);
    let _ = control.flush();
}

impl Local {
    /// Offers an exact snapshot for pull migration on this node. The caller seals the single-use websocket secrets
    /// before returning them through the agent journal.
    ///
    /// # Errors
    /// Returns an error if Incus refuses the migration or omits a required capability.
    pub fn migration_offer(
        &self,
        path: &str,
        body: &Value,
        deadline: Instant,
    ) -> Result<(String, std::collections::BTreeMap<String, String>), Failure> {
        if !path.starts_with("/1.0/")
            || path.contains(char::is_whitespace)
            || !path.contains("/snapshots/")
            || body["migration"] != true
            || body.get("target").is_some()
        {
            return Err(Failure::new(
                "incus.input_invalid",
                "expected a snapshot migration",
            ));
        }
        let (code, response) = self
            .server
            .until(deadline)
            .envelope("POST", path, Some(body))?;
        crate::volume::parse_push_sink_operation(path, code, &response)
    }

    /// Opens a local push receiver. Only the initial answer contains the operation's
    /// WebSocket secrets. The caller must bridge them before waiting for completion.
    ///
    /// # Errors
    /// Returns an error if the request is not a push or Incus omits a required socket.
    pub fn migration_sink(
        &self,
        path: &str,
        body: &Value,
        deadline: Instant,
    ) -> Result<(String, std::collections::BTreeMap<String, String>), Failure> {
        query_path(path)?;
        if body["source"]["type"] != "migration" || body["source"]["mode"] != "push" {
            return Err(Failure::new(
                "incus.input_invalid",
                "expected a push receiver",
            ));
        }
        let (code, response) = self
            .server
            .until(deadline)
            .envelope("POST", path, Some(body))?;
        crate::volume::parse_push_sink_operation(path, code, &response).map_err(|e| {
            if body["source"]["volume_only"] == false && e.detail.contains("GUID mismatch") {
                Failure::new("incus.guid_mismatch", "volume snapshot GUID mismatch")
            } else {
                Failure::new(e.code, "could not open migration receiver")
            }
        })
    }

    /// Waits on a locally opened migration. Only fixed categories can reach logs and receipts.
    /// Incus error text can include WebSocket URLs and secrets.
    ///
    /// # Errors
    /// Returns an error on an invalid operation reference, failed migration or timeout, and
    /// [`OPERATION_GONE`](crate::OPERATION_GONE) when Incus no longer holds the operation.
    pub fn finish_migration(&self, operation: &str, deadline: Instant) -> Result<(), Failure> {
        let id = operation
            .strip_prefix("/1.0/operations/")
            .unwrap_or_default();
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(Failure::new(
                "incus.input_invalid",
                "invalid migration operation",
            ));
        }
        self.server
            .until(deadline)
            .wait_result(operation)
            .map(drop)
            .map_err(migration_failure)
    }
}

fn migration_failure(error: WaitError) -> Failure {
    let (code, category) = match error {
        WaitError::Transport(e) if e.code == TIMEOUT => (TIMEOUT, "timeout"),
        WaitError::Transport(_) => (API_FAILED, "transport"),
        WaitError::Response(e) if e.code == crate::OPERATION_GONE => {
            (e.code, "operation not found")
        }
        WaitError::Response(_) => (API_FAILED, "invalid response"),
        WaitError::Operation(meta) => {
            let detail = meta["err"].as_str().unwrap_or_default();
            let category = match meta["status_code"].as_u64() {
                Some(401) => "cancelled",
                Some(400) if detail.contains("GUID mismatch") => "GUID mismatch",
                Some(400) => "operation failed",
                _ => "invalid response",
            };
            (API_FAILED, category)
        }
    };
    Failure::new(code, format!("snapshot migration failed ({category})"))
}

type Migration = (String, std::collections::BTreeMap<String, String>);

fn volume_path(project: &str, pool: &str, name: &str) -> Result<String, Failure> {
    if ![project, pool, name]
        .iter()
        .all(|s| crate::NAME.is_match(s))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "invalid custom volume name",
        ));
    }
    Ok(format!(
        "/1.0/storage-pools/{pool}/volumes/custom/{name}?project={project}"
    ))
}

impl Local {
    /// Offers a whole custom volume and its snapshots. No caller-supplied path or target.
    ///
    /// # Errors
    /// Returns an error on an invalid name, refused offer or missing capabilities.
    pub fn volume_offer(
        &self,
        project: &str,
        pool: &str,
        name: &str,
        deadline: Instant,
    ) -> Result<Migration, Failure> {
        let path = volume_path(project, pool, name)?;
        let body = json!({"name":name, "migration":true, "live":false, "volume_only":false});
        let (code, response) = self
            .server
            .until(deadline)
            .envelope("POST", &path, Some(&body))?;
        crate::volume::parse_push_sink_operation(&path, code, &response)
    }

    /// Transfers a custom volume and its snapshots between two operations on this daemon.
    /// Both operations share one deadline, including the four WebSocket handshakes. The receiver keeps the snapshots
    /// `kept` although the source has none of them.
    ///
    /// # Errors
    /// Returns an error if either operation fails, the bridge fails or the deadline expires.
    pub fn migrate_volume(
        &self,
        project: &str,
        pool: &str,
        source: &str,
        receiver: &Value,
        kept: &[KeptSnapshot],
        deadline: Instant,
    ) -> Result<(), Failure> {
        let name = receiver["name"].as_str().unwrap_or_default();
        volume_path(project, pool, name)?;
        if name == source
            || receiver["source"]["volume_only"] != false
            || receiver["source"]["live"] != false
        {
            return Err(Failure::new(
                "incus.input_invalid",
                "invalid local volume receiver",
            ));
        }
        let offer = self.volume_offer(project, pool, source, deadline)?;
        let path = format!("/1.0/storage-pools/{pool}/volumes/custom?project={project}");
        let sink = self
            .migration_sink(&path, receiver, deadline)
            .inspect_err(|_| self.cancel_migration(&offer.0))?;
        self.bridge_volumes(&offer, &sink, kept, deadline)
    }

    fn cancel_migration(&self, operation: &str) {
        let until = Instant::now() + std::time::Duration::from_secs(10);
        let _ = self.change::<Value>("DELETE", operation, None, None, until);
    }

    fn bridge_volumes(
        &self,
        source: &Migration,
        target: &Migration,
        kept: &[KeptSnapshot],
        deadline: Instant,
    ) -> Result<(), Failure> {
        // A synchronous executor may already be inside Tokio. The scoped runtime
        // drops all four sockets together and joins both blocking operation waits.
        let result = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .spawn_scoped(scope, || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| bridge_error())?;
                    runtime.block_on(async {
                        tokio::time::timeout_at(
                            deadline.into(),
                            self.transfer(source, target, kept, deadline),
                        )
                        .await
                        .map_err(|_| Failure::new(TIMEOUT, "local volume migration timed out"))?
                    })
                })
                .map_err(|_| bridge_error())?
                .join()
                .map_err(|_| bridge_error())?
        });
        if result.is_err() {
            self.cancel_migration(&source.0);
            self.cancel_migration(&target.0);
        }
        result
    }

    async fn transfer(
        &self,
        source: &Migration,
        target: &Migration,
        kept: &[KeptSnapshot],
        deadline: Instant,
    ) -> Result<(), Failure> {
        let server = self.server.until(deadline);
        let handshake =
            server.until(deadline.min(Instant::now() + std::time::Duration::from_secs(90)));
        let endpoint = &handshake;
        let connect = |channel| async move {
            let a = migration_socket(endpoint, source, channel).await?;
            let b = migration_socket(endpoint, target, channel).await?;
            Ok::<_, Failure>((a, b))
        };
        let (control, fs) = tokio::time::timeout(std::time::Duration::from_secs(90), async {
            tokio::try_join!(connect("control"), connect("fs"))
        })
        .await
        .map_err(|_| Failure::new(TIMEOUT, "local volume handshake timed out"))??;
        let wait = |op: &Migration, peer: &Migration| {
            let server = server.clone();
            let local = self.clone();
            let (operation, sibling) = (op.0.clone(), peer.0.clone());
            tokio::task::spawn_blocking(move || {
                server
                    .wait(&operation)
                    .inspect_err(|_| local.cancel_migration(&sibling))
            })
        };
        let a = wait(source, target);
        let b = wait(target, source);
        let completed = async {
            let (first, second) = tokio::try_join!(a, b).map_err(|_| bridge_error())?;
            if [&first, &second].iter().any(|r| {
                r.as_ref()
                    .is_err_and(|e| e.detail.contains("GUID mismatch"))
            }) {
                return Err(Failure::new(
                    "incus.guid_mismatch",
                    "local volume snapshot GUID mismatch",
                ));
            }
            first
                .and(second)
                .map_err(|e| Failure::new(e.code, "local volume migration failed"))
        };
        tokio::pin!(completed);
        tokio::select! {
            result = &mut completed => result,
            _ = async {
                tokio::join!(
                    bridge_channel(control, 1, |m| Some(control_header(m, kept))),
                    // The index header, then the ZFS header. Streams follow.
                    bridge_channel(fs, 2, |m| zfs_header(m, kept)),
                )
            } => completed.await,
        }
    }
}

type VolumeSocket = tokio_websockets::WebSocketStream<tokio::net::UnixStream>;

fn bridge_error() -> Failure {
    Failure::new(API_FAILED, "local volume WebSocket failed")
}

async fn migration_socket(
    server: &NodeSystem,
    operation: &Migration,
    channel: &str,
) -> Result<VolumeSocket, Failure> {
    if operation.1.len() != 2 || operation.1.get("control") == operation.1.get("fs") {
        return Err(bridge_error());
    }
    let secret = operation
        .1
        .get(channel)
        .filter(|s| {
            s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        })
        .ok_or_else(bridge_error)?;
    let socket = server.stream().map_err(|_| bridge_error())?;
    socket.set_nonblocking(true).map_err(|_| bridge_error())?;
    let socket = tokio::net::UnixStream::from_std(socket).map_err(|_| bridge_error())?;
    let url = format!("ws://incus{}/websocket?secret={secret}", operation.0);
    tokio_websockets::ClientBuilder::new()
        .uri(&url)
        .map_err(|_| bridge_error())?
        .connect_on(socket)
        .await
        .map(|(ws, _)| ws)
        .map_err(|_| bridge_error())
}

/// Forwards both directions. `edit` may replace each of the source's first `headers` binary messages.
async fn bridge_channel(
    (mut source, mut target): (VolumeSocket, VolumeSocket),
    mut headers: usize,
    edit: impl Fn(&[u8]) -> Option<Vec<u8>>,
) {
    use futures::{SinkExt as _, StreamExt as _};
    loop {
        let (message, to, sent) = tokio::select! {
            m = source.next() => (m, &mut target, true),
            m = target.next() => (m, &mut source, false),
        };
        // Incus may drop a stream at EOF. Only the two operation receipts prove success.
        let Some(Ok(mut message)) = message else {
            return;
        };
        if message.is_close() {
            return;
        }
        if sent && message.is_binary() && headers > 0 {
            headers -= 1;
            if let Some(edited) = edit(message.as_payload()) {
                message = tokio_websockets::Message::binary(edited);
            }
        }
        if (message.is_binary() || message.is_text()) && to.send(message).await.is_err() {
            return;
        }
    }
}

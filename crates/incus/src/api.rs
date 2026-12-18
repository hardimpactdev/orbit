//! A minimal client of the Incus REST API over its unix socket: one HTTP/1.0 request per connection, so the answer is never
//! chunked and ends when Incus closes the connection.

use std::io::{Read as _, Write as _};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, ResolveFlags};
use serde_json::Value;

use crate::Failure;

/// The code for a request Incus did not answer as expected.
pub(crate) const API_FAILED: &str = "incus.api_failed";
/// The code for a background operation that did not finish within the order's budget.
pub(crate) const TIMEOUT: &str = "incus.operation_timeout";
/// The largest answer read from Incus.
pub(crate) const MAX_ANSWER: usize = 4 * 1024 * 1024;
/// How often the ready wait asks again, as `incus admin waitready` does.
const READY_POLL: Duration = Duration::from_millis(500);

/// The Incus server behind one unix socket, reached within one deadline.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    socket: PathBuf,
    /// The folder, opened `O_PATH`, under which `socket` is resolved at each connect, or `None` for a Node path.
    root: Option<Arc<OwnedFd>>,
    /// Whether the socket's final component is opened without following a link.
    nofollow: bool,
    deadline: Instant,
}

/// A socket with one absolute deadline for headers and each fragment of a body.
pub(crate) struct DeadlineStream {
    stream: UnixStream,
    deadline: Instant,
}

impl DeadlineStream {
    fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| std::io::ErrorKind::TimedOut.into())
    }
}

impl std::io::Read for DeadlineStream {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(data)
    }
}

impl std::io::Write for DeadlineStream {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// One answer of the Incus API.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Answer {
    /// A finished request: its metadata.
    Sync(Value),
    /// A background operation: its URL, such as `/1.0/operations/<uuid>`.
    Async(String),
    /// An error with its HTTP code.
    Error(u16, String),
}

impl NodeSystem {
    /// The Incus server behind `socket`, every request finished by `deadline`.
    pub fn new(socket: impl Into<PathBuf>, deadline: Instant) -> Self {
        Self {
            socket: socket.into(),
            root: None,
            nofollow: false,
            deadline,
        }
    }

    /// The same server, its socket resolved inside `root` at each connect with neither final component followed: `root` is opened
    /// once, `O_PATH | O_NOFOLLOW`, and the socket's own final link is refused.
    pub(crate) fn in_root_nofollow(mut self, root: &str) -> Result<Self, Failure> {
        let folder = rustix::fs::open(
            root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| Failure::new(API_FAILED, format!("socket_root {root}: {error}")))?;
        self.root = Some(Arc::new(folder));
        self.nofollow = true;
        Ok(self)
    }

    /// The same server and root, with another deadline.
    pub(crate) fn until(&self, deadline: Instant) -> Self {
        Self {
            deadline,
            ..self.clone()
        }
    }

    /// The same server, its socket resolved inside `root` at each connect: `root` is opened once as an `O_PATH` folder, here.
    pub(crate) fn in_root(mut self, root: &str) -> Result<Self, Failure> {
        let folder = rustix::fs::open(
            root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| Failure::new(API_FAILED, format!("socket_root {root}: {error}")))?;
        self.root = Some(Arc::new(folder));
        Ok(self)
    }

    /// Waits until Incus answers `GET /internal/ready` with HTTP 200, as `incus admin waitready` does: the answer is read to its end, and its body is not parsed.
    /// The connect and the request are tried again every 500 ms, whatever failed, until the deadline.
    pub(crate) fn wait_ready(&self) -> Result<(), Failure> {
        loop {
            if self
                .exchange("GET", "/internal/ready", None, None)
                .is_ok_and(|raw| status(&raw) == Some(200))
            {
                return Ok(());
            }
            let left = self.remaining().ok_or_else(|| {
                Failure::new(TIMEOUT, "GET /internal/ready: not ready at the deadline")
            })?;
            std::thread::sleep(left.min(READY_POLL));
        }
    }

    /// No test reaches a real Incus: a test names a socket it owns, or a root it made. A connect to the default socket outside a
    /// root panics before it opens anything.
    #[cfg(test)]
    fn never_the_default_socket(&self) {
        assert!(
            self.root.is_some() || self.socket != Path::new(crate::DEFAULT_SOCKET),
            "a test reached the default socket {}",
            self.socket.display()
        );
    }

    /// The socket path the server is reached at, as the order selected it.
    #[cfg(test)]
    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    /// The order's deadline.
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(crate) fn remaining(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Whole seconds left before the deadline, at least one.
    pub(crate) fn seconds_left(&self) -> u64 {
        self.remaining().map_or(1, |left| left.as_secs().max(1))
    }

    /// Sends one request and answers Incus's envelope. The connect, every write, every read and the answer itself share the
    /// one deadline: an answer that arrives in slow fragments fails once the deadline passes.
    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Answer, Failure> {
        self.send(method, path, body, None)
            .map(|(answer, _)| answer)
    }

    /// Sends one request, with `If-Match` when an `ETag` is given, and answers Incus's envelope and the answer's `ETag`.
    pub(crate) fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_match: Option<&str>,
    ) -> Result<(Answer, Option<String>), Failure> {
        let raw = self.exchange(method, path, body, if_match)?;
        parse(&raw).map_err(|detail| Failure::new(API_FAILED, format!("{method} {path}: {detail}")))
    }

    /// Sends one request and answers the whole Incus envelope as JSON, with its HTTP status: an async answer's `metadata`, which a
    /// later read of the operation does not repeat in full (an exec's websocket secrets), stays readable.
    pub(crate) fn envelope(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), Failure> {
        let raw = self.exchange(method, path, body, None)?;
        let failed = |detail: &str| Failure::new(API_FAILED, format!("{method} {path}: {detail}"));
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| failed("an answer without headers"))?;
        let code = status(&raw).ok_or_else(|| failed("an answer without a status"))?;
        let envelope = serde_json::from_slice(&raw[split + 4..])
            .map_err(|_| failed("an answer that is not JSON"))?;
        Ok((code, envelope))
    }

    /// Sends one request and answers the raw HTTP answer, within the deadline.
    fn exchange(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_match: Option<&str>,
    ) -> Result<Vec<u8>, Failure> {
        let content = body.map(Value::to_string).unwrap_or_default();
        let condition = if_match
            .map(|etag| format!("If-Match: {etag}\r\n"))
            .unwrap_or_default();
        let headers = format!("Content-Type: application/json\r\n{condition}");
        let length = u64::try_from(content.len())
            .map_err(|error| Failure::new(API_FAILED, error.to_string()))?;
        self.exchange_stream(method, path, &headers, length, content.as_bytes())
    }

    /// Streams a backup into Incus and waits for the import operation.
    pub(crate) fn upload_backup(
        &self,
        path: &str,
        headers: &str,
        size: u64,
        file: impl std::io::Read,
    ) -> Result<(), Failure> {
        let raw = self.exchange_stream("POST", path, headers, size, file)?;
        match parse(&raw)
            .map_err(|detail| Failure::new(API_FAILED, detail))?
            .0
        {
            Answer::Async(operation) => self.wait(&operation),
            Answer::Error(_, _) => Err(Failure::new(API_FAILED, "Incus refused the backup")),
            Answer::Sync(_) => Err(Failure::new(
                API_FAILED,
                "Incus did not return a backup operation",
            )),
        }
    }

    fn exchange_stream(
        &self,
        method: &str,
        path: &str,
        headers: &str,
        length: u64,
        content: impl std::io::Read,
    ) -> Result<Vec<u8>, Failure> {
        let late = || Failure::new(TIMEOUT, format!("{method} {path}: past the deadline"));
        let io = |error: std::io::Error| {
            let code = if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) {
                TIMEOUT
            } else {
                API_FAILED
            };
            Failure::new(code, format!("{method} {path}: {error}"))
        };
        let mut stream = self.timed_stream().map_err(io)?;
        write!(
            stream,
            "{method} {path} HTTP/1.0\r\nHost: incus\r\nContent-Length: {length}\r\n{headers}\r\n"
        )
        .map_err(io)?;
        if std::io::copy(&mut content.take(length), &mut stream).map_err(io)? != length {
            return Err(io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        let mut raw = Vec::new();
        let limit =
            u64::try_from(MAX_ANSWER).map_err(|error| io(std::io::Error::other(error)))? + 1;
        stream.take(limit).read_to_end(&mut raw).map_err(io)?;
        if raw.len() > MAX_ANSWER {
            return Err(Failure::new(
                API_FAILED,
                format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
            ));
        }
        if self.remaining().is_none() {
            return Err(late());
        }
        Ok(raw)
    }

    pub(crate) fn timed_stream(&self) -> std::io::Result<DeadlineStream> {
        Ok(DeadlineStream {
            stream: self.connect()?,
            deadline: self.deadline,
        })
    }

    /// One connection to the server within the time left, for a websocket of an operation ([`crate::local`]).
    pub(crate) fn stream(&self) -> std::io::Result<UnixStream> {
        self.connect()
    }

    /// Connects within the time left. A unix connect blocks while the server's backlog is full, so it runs on its own thread,
    /// which ends with the connect.
    fn connect(&self) -> std::io::Result<UnixStream> {
        #[cfg(test)]
        self.never_the_default_socket();
        let left = self.remaining().ok_or(std::io::ErrorKind::TimedOut)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let socket = self.socket.clone();
        let root = self.root.clone();
        let final_link = if self.nofollow {
            OFlags::NOFOLLOW
        } else {
            OFlags::empty()
        };
        let deadline = self.deadline;
        std::thread::spawn(move || {
            let _ = sender.send(match root {
                None => UnixStream::connect(socket),
                Some(root) => connect_in_root(&root, &socket, final_link, deadline),
            });
        });
        receiver
            .recv_timeout(left)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
    }
}

/// Resolves `socket` inside `root` with `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`, so every link, absolute or with
/// `..`, stays under `root`, and a `/proc` magic link fails. It connects through `/proc/self/fd/<fd>` of what it resolved.
///
/// The kernel answers `EAGAIN` when a rename or mount anywhere on the Node runs while it resolves a `..` inside the root, as
/// it cannot then prove the `..` stayed inside. That is no failure of the socket: the resolution is tried again until
/// `deadline`, and an `EAGAIN` still left then is a timeout.
fn connect_in_root(
    root: &OwnedFd,
    socket: &Path,
    final_link: OFlags,
    deadline: Instant,
) -> std::io::Result<UnixStream> {
    let resolved = loop {
        match rustix::fs::openat2(
            root,
            socket,
            OFlags::PATH | OFlags::CLOEXEC | final_link,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        ) {
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                std::thread::yield_now();
            }
            Err(rustix::io::Errno::AGAIN) => return Err(std::io::ErrorKind::TimedOut.into()),
            resolved => break resolved?,
        }
    };
    if final_link.contains(OFlags::NOFOLLOW)
        && rustix::fs::FileType::from_raw_mode(rustix::fs::fstat(&resolved)?.st_mode)
            != rustix::fs::FileType::Socket
    {
        return Err(std::io::Error::other("the socket path is not a socket"));
    }
    UnixStream::connect(format!("/proc/self/fd/{}", resolved.as_raw_fd()))
}

/// The status code of one HTTP answer's status line, such as 200 in `HTTP/1.0 200 OK`.
pub(crate) fn status(raw: &[u8]) -> Option<u16> {
    let line = raw.split(|byte| *byte == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.trim_end_matches('\r').split(' ');
    parts
        .next()
        .filter(|version| version.starts_with("HTTP/"))?;
    parts.next()?.parse().ok()
}

/// Parses one HTTP answer that holds an Incus envelope, and its `ETag`.
pub(crate) fn parse(raw: &[u8]) -> Result<(Answer, Option<String>), String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("an answer without headers")?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| "headers that are not UTF-8")?;
    let status: u16 = head
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("an answer without a status")?;
    if head
        .lines()
        .any(|line| line.to_ascii_lowercase().replace(' ', "") == "transfer-encoding:chunked")
    {
        return Err("a chunked answer".to_owned());
    }
    let etag = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("etag")
            .then(|| value.trim().to_owned())
    });
    let envelope: Value = serde_json::from_slice(&raw[split + 4..])
        .map_err(|error| format!("HTTP {status}: an answer that is not JSON: {error}"))?;
    let answer = match envelope.get("type").and_then(Value::as_str) {
        Some("sync") if (200..300).contains(&status) => Ok(Answer::Sync(
            envelope.get("metadata").cloned().unwrap_or(Value::Null),
        )),
        Some("async") if (200..300).contains(&status) => envelope
            .get("operation")
            .and_then(Value::as_str)
            .filter(|url| {
                url.starts_with("/1.0/operations/") && !url.contains(['?', ' ', '\r', '\n'])
            })
            .map(|url| Answer::Async(url.to_owned()))
            .ok_or_else(|| "an async answer without an operation".to_owned()),
        Some("error") => {
            let code = envelope
                .get("error_code")
                .and_then(Value::as_u64)
                .and_then(|code| u16::try_from(code).ok())
                .unwrap_or(status);
            Ok(Answer::Error(
                code,
                envelope
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ))
        }
        _ => Err(format!("HTTP {status}: an unknown envelope")),
    }?;
    Ok((answer, etag))
}

impl NodeSystem {
    /// Reads one object: its metadata and `ETag`, or `None` when Incus answers 404.
    pub(crate) fn get(&self, path: &str) -> Result<Option<(Value, Option<String>)>, Failure> {
        match self.send("GET", path, None, None)? {
            (Answer::Sync(metadata), etag) => Ok(Some((metadata, etag))),
            (Answer::Error(404, _), _) => Ok(None),
            (answer, _) => Err(Failure::new(API_FAILED, format!("GET {path}: {answer:?}"))),
        }
    }

    /// Sends one change and, when Incus runs it in the background, waits for its operation within the deadline. A `DELETE`
    /// carries no body.
    pub(crate) fn change(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_match: Option<&str>,
    ) -> Result<(), Failure> {
        match self.send(method, path, body, if_match)? {
            (Answer::Sync(_), _) => Ok(()),
            (Answer::Async(operation), _) => self.wait(&operation),
            (Answer::Error(code, error), _) => Err(Failure::new(
                API_FAILED,
                format!("{method} {path}: {code} {error}"),
            )),
        }
    }

    /// Waits for one background operation within the deadline: Incus holds each wait at most the whole seconds left.
    pub(crate) fn wait(&self, operation: &str) -> Result<(), Failure> {
        self.finished(operation).map(drop)
    }

    /// The body of one plain answer, such as a log file, that is not an Incus envelope: HTTP 200, else a failure.
    pub(crate) fn body(&self, path: &str) -> Result<Vec<u8>, Failure> {
        let raw = self.exchange("GET", path, None, None)?;
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| {
                Failure::new(API_FAILED, format!("GET {path}: an answer without headers"))
            })?;
        if status(&raw) != Some(200) {
            return Err(Failure::new(
                API_FAILED,
                format!("GET {path}: HTTP {:?}", status(&raw)),
            ));
        }
        Ok(raw[split + 4..].to_vec())
    }

    /// The volume copies still running in a project. Incus names no resource on a copy's operation, so every running copy
    /// in the project counts.
    pub(crate) fn copies(&self, project: &str) -> Result<Vec<String>, Failure> {
        let path = format!("/1.0/operations?project={project}&recursion=1");
        let (operations, _) = self
            .get(&path)?
            .ok_or_else(|| Failure::new(API_FAILED, "no operations list"))?;
        let mut found = Vec::new();
        for operation in operations["running"].as_array().into_iter().flatten() {
            if operation["description"] == "Copying storage volume" {
                let id = operation["id"]
                    .as_str()
                    .filter(|id| crate::NAME.is_match(id))
                    .ok_or_else(|| Failure::new(API_FAILED, "an operation without an id"))?;
                found.push(format!("/1.0/operations/{id}"));
            }
        }
        Ok(found)
    }

    /// [`NodeSystem::wait`], answering the finished operation's metadata.
    pub(crate) fn finished(&self, operation: &str) -> Result<Value, Failure> {
        self.wait_result(operation).map_err(|error| match error {
            WaitError::Transport(e) | WaitError::Response(e) => e,
            WaitError::Operation(metadata) => Failure::new(
                API_FAILED,
                format!(
                    "{operation}: {} {}",
                    metadata["status"].as_str().unwrap_or("failed"),
                    metadata["err"].as_str().unwrap_or("")
                ),
            ),
        })
    }

    /// Keep the cause separate until the caller chooses what is safe to report.
    pub(crate) fn wait_result(&self, operation: &str) -> Result<Value, WaitError> {
        loop {
            let path = format!("{operation}/wait?timeout={}", self.seconds_left());
            let raw = self
                .exchange("GET", &path, None, None)
                .map_err(WaitError::Transport)?;
            let response = |code, detail: String| {
                WaitError::Response(Failure::new(code, format!("GET {path}: {detail}")))
            };
            let (answer, _) = parse(&raw).map_err(|e| response(API_FAILED, e))?;
            let metadata = match answer {
                Answer::Sync(metadata) => metadata,
                Answer::Error(404, _) => {
                    return Err(response(crate::OPERATION_GONE, format!("{answer:?}")))
                }
                _ => return Err(response(API_FAILED, format!("{answer:?}"))),
            };
            match metadata["status_code"].as_u64() {
                Some(200) => return Ok(metadata),
                // Created, started, running, pending: not finished within this wait.
                Some(100..=106) => {
                    if self.remaining().is_none() {
                        return Err(WaitError::Transport(Failure::new(
                            TIMEOUT,
                            format!("{operation} still runs at the deadline"),
                        )));
                    }
                }
                _ => return Err(WaitError::Operation(metadata)),
            }
        }
    }
}

pub(crate) enum WaitError {
    Transport(Failure),
    Response(Failure),
    Operation(Value),
}

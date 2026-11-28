//! A minimal client of the Docker Engine API over its unix socket: one HTTP/1.0 request per connection, so the answer is
//! never chunked and ends when Docker closes the connection.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::Failure;

/// The code for a request Docker did not answer as expected.
pub(crate) const API_FAILED: &str = "docker.api_failed";
/// The code for an order that did not finish within its budget.
pub(crate) const TIMEOUT: &str = "docker.timeout";
/// The largest answer read from Docker.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// The Docker Engine behind one unix socket, reached within one deadline.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    socket: PathBuf,
    deadline: Instant,
}

/// One answer of the Docker API: its HTTP status and its JSON body, `Null` when it has none.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Answer {
    pub(crate) status: u16,
    pub(crate) body: Value,
}

impl NodeSystem {
    /// The Docker Engine behind `socket`, every request finished by `deadline`.
    pub fn new(socket: impl Into<PathBuf>, deadline: Instant) -> Self {
        Self {
            socket: socket.into(),
            deadline,
        }
    }

    pub(crate) fn remaining(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    /// Sends one request and answers Docker's status and body. The connect, every write, every read and the answer itself
    /// share the one deadline: an answer that arrives in slow fragments fails once the deadline passes.
    pub(crate) fn request(&self, method: &str, path: &str) -> Result<Answer, Failure> {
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
        let mut stream = self.connect().map_err(io)?;
        let request =
            format!("{method} {path} HTTP/1.0\r\nHost: docker\r\nContent-Length: 0\r\n\r\n");
        let mut sent = 0;
        while sent < request.len() {
            stream
                .set_write_timeout(Some(self.remaining().ok_or_else(late)?))
                .map_err(io)?;
            match stream.write(&request.as_bytes()[sent..]) {
                Ok(0) => {
                    return Err(Failure::new(
                        API_FAILED,
                        format!("{method} {path}: the socket closed"),
                    ))
                }
                Ok(written) => sent += written,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io(error)),
            }
        }
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            stream
                .set_read_timeout(Some(self.remaining().ok_or_else(late)?))
                .map_err(io)?;
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io(error)),
            }
            if raw.len() > MAX_ANSWER {
                return Err(Failure::new(
                    API_FAILED,
                    format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
                ));
            }
        }
        if self.remaining().is_none() {
            return Err(late());
        }
        parse(&raw).map_err(|detail| Failure::new(API_FAILED, format!("{method} {path}: {detail}")))
    }

    /// Connects within the time left. A unix connect blocks while the server's backlog is full, so it runs on its own thread,
    /// which ends with the connect.
    fn connect(&self) -> std::io::Result<UnixStream> {
        let left = self.remaining().ok_or(std::io::ErrorKind::TimedOut)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let socket = self.socket.clone();
        std::thread::spawn(move || {
            let _ = sender.send(UnixStream::connect(socket));
        });
        receiver
            .recv_timeout(left)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
    }
}

/// Parses one HTTP answer: its status, and its body as JSON when it has one.
fn parse(raw: &[u8]) -> Result<Answer, String> {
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
    let content = &raw[split + 4..];
    let body = if content.iter().all(u8::is_ascii_whitespace) {
        Value::Null
    } else {
        serde_json::from_slice(content)
            .map_err(|error| format!("HTTP {status}: an answer that is not JSON: {error}"))?
    };
    Ok(Answer { status, body })
}

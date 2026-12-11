//! A small HTTP/1.1 client for Caddy's admin API on its Unix socket. One connection per request; Caddy answers each
//! change only once it has applied it (or rolled it back).
//!
//! Every configuration change makes Caddy start a new admin server on the same socket and shut the old one down in the
//! background. Until the old server closes its listener, it can accept the next connection too, and Go's HTTP server
//! closes a connection whose request it reads after its shutdown began, without an answer and without handling it. So a
//! request sent just after a change can find its connection closed before any answer: it goes out again on a new
//! connection. Every admin request the agent sends is idempotent (a whole configuration, a whole object, a read), so a
//! request Caddy did handle and then lost the answer of is also safe to send again.

use std::path::PathBuf;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::UnixStream;

/// The longest Caddy may take to answer one admin request. A load provisions every app before it answers.
const ANSWER: Duration = Duration::from_secs(120);

/// How many times a request goes out while Caddy closes its connection without an answer. An old admin server closes
/// its listener right after its shutdown begins, so a new connection reaches the new server; the third attempt covers a
/// connection the old server accepted in between.
const ATTEMPTS: usize = 3;

/// Caddy's admin endpoint at a Unix socket.
#[derive(Debug, Clone)]
pub struct Admin {
    socket: PathBuf,
}

/// Why an admin request failed.
#[derive(Debug)]
pub enum AdminError {
    /// The socket could not be reached or the exchange broke off.
    Unreachable(String),
    /// Caddy answered with an error status; `message` is its error text.
    Refused { status: StatusCode, message: String },
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreachable(e) => write!(f, "caddy.admin_unreachable: {e}"),
            Self::Refused { status, message } => {
                write!(f, "caddy.admin_refused: {status}: {message}")
            }
        }
    }
}

impl std::error::Error for AdminError {}

/// What `GET /pki/ca/<id>` answers.
#[cfg(test)]
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AuthorityInfo {
    pub root_certificate: String,
    pub intermediate_certificate: String,
}

impl Admin {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    #[cfg(test)]
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// `POST /load`: replaces the whole configuration. Caddy skips a configuration equal to the one it runs unless
    /// `reread`, which makes it provision everything again and read the files the configuration names.
    pub async fn load<T: Serialize + ?Sized>(
        &self,
        config: &T,
        reread: bool,
    ) -> Result<(), AdminError> {
        self.send(Method::POST, "/load", Some((json(config)?, reread)))
            .await
            .map(drop)
    }

    /// `PATCH /id/<id>`: replaces the object with `@id` `id`.
    pub async fn patch_id<T: Serialize + ?Sized>(
        &self,
        id: &str,
        value: &T,
    ) -> Result<(), AdminError> {
        self.send(
            Method::PATCH,
            &format!("/id/{id}"),
            Some((json(value)?, false)),
        )
        .await
        .map(drop)
    }

    /// `PATCH /config/<path>`: replaces the existing value at `path`.
    pub async fn patch_config<T: Serialize + ?Sized>(
        &self,
        path: &str,
        value: &T,
    ) -> Result<(), AdminError> {
        self.send(
            Method::PATCH,
            &format!("/config/{path}"),
            Some((json(value)?, false)),
        )
        .await
        .map(drop)
    }

    /// Reads an installed Route object by its Caddy ID.
    pub async fn route(&self, id: &str) -> Result<super::config::Route, AdminError> {
        let body = self.send(Method::GET, &format!("/id/{id}"), None).await?;
        serde_json::from_slice(&body).map_err(|e| AdminError::Unreachable(e.to_string()))
    }

    /// `GET /metrics`: Caddy's metrics in the Prometheus text format.
    pub async fn metrics(&self) -> Result<String, AdminError> {
        let body = self.send(Method::GET, "/metrics", None).await?;
        String::from_utf8(body.to_vec()).map_err(|e| AdminError::Unreachable(e.to_string()))
    }

    /// `GET /config/<path>` read as `T`.
    pub async fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, AdminError> {
        let body = self
            .send(Method::GET, &format!("/config/{path}"), None)
            .await?;
        serde_json::from_slice(&body).map_err(|e| AdminError::Unreachable(e.to_string()))
    }

    /// `GET /pki/ca/<id>`: the authority's root and intermediate certificates.
    #[cfg(test)]
    pub async fn authority(&self, id: &str) -> Result<AuthorityInfo, AdminError> {
        let body = self
            .send(Method::GET, &format!("/pki/ca/{id}"), None)
            .await?;
        serde_json::from_slice(&body).map_err(|e| AdminError::Unreachable(e.to_string()))
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<(Vec<u8>, bool)>,
    ) -> Result<Bytes, AdminError> {
        let body = body.map(|(bytes, reread)| (Bytes::from(bytes), reread));
        let attempts = async {
            let mut attempt = 1;
            loop {
                match self.exchange(method.clone(), path, body.clone()).await {
                    Err(Failure::Unanswered(e)) if attempt < ATTEMPTS => {
                        tracing::debug!(%method, path, attempt, error = %e, "caddy closed the admin connection without an answer, sending again");
                        attempt += 1;
                    }
                    Err(Failure::Unanswered(e)) | Err(Failure::Admin(e)) => return Err(e),
                    Ok(bytes) => return Ok(bytes),
                }
            }
        };
        tokio::time::timeout(ANSWER, attempts).await.map_err(|_| {
            AdminError::Unreachable(format!("no answer within {}s", ANSWER.as_secs()))
        })?
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<(Bytes, bool)>,
    ) -> Result<Bytes, Failure> {
        let unreachable = |e: &dyn std::fmt::Display| {
            Failure::Admin(AdminError::Unreachable(format!(
                "{}: {e}",
                self.socket.display()
            )))
        };
        let stream = UnixStream::connect(&self.socket)
            .await
            .map_err(|e| unreachable(&e))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| unreachable(&e))?;
        let driver = tokio::spawn(connection);
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(hyper::header::HOST, "caddy");
        let body = match body {
            Some((bytes, reread)) => {
                request = request.header(hyper::header::CONTENT_TYPE, "application/json");
                if reread {
                    request = request.header(hyper::header::CACHE_CONTROL, "must-revalidate");
                }
                bytes
            }
            None => Bytes::new(),
        };
        let request = request.body(Full::new(body)).map_err(|e| unreachable(&e))?;
        let response = sender.send_request(request).await.map_err(|e| {
            if unanswered(&e) {
                Failure::Unanswered(AdminError::Unreachable(format!(
                    "{}: {e}",
                    self.socket.display()
                )))
            } else {
                unreachable(&e)
            }
        })?;
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .map_err(|e| unreachable(&e))?
            .to_bytes();
        driver.abort();
        if status.is_success() {
            return Ok(bytes);
        }
        #[derive(serde::Deserialize)]
        struct Refusal {
            error: String,
        }
        let message = serde_json::from_slice::<Refusal>(&bytes).map_or_else(
            |_| String::from_utf8_lossy(&bytes).trim().to_owned(),
            |r| r.error,
        );
        Err(Failure::Admin(AdminError::Refused { status, message }))
    }
}

/// Why one exchange failed.
enum Failure {
    /// Caddy closed the connection before any answer: the request goes out again.
    Unanswered(AdminError),
    Admin(AdminError),
}

/// Whether Caddy closed the connection before it sent any of the answer: the connection ended while the answer was
/// awaited, or broke off while the request was still being sent (an unread body makes the close a reset).
fn unanswered(e: &hyper::Error) -> bool {
    if e.is_incomplete_message() || e.is_canceled() {
        return true;
    }
    let mut source = std::error::Error::source(e);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
            );
        }
        source = cause.source();
    }
    false
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, AdminError> {
    serde_json::to_vec(value).map_err(|e| AdminError::Unreachable(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::UnixListener;

    use super::*;

    /// How a stand-in admin server treats a connection.
    #[derive(Clone, Copy)]
    enum Answer {
        /// Reads the request's head, then closes without an answer (an old admin server in its shutdown).
        Close,
        /// Reads the whole request and answers `status` with `body`.
        Status(u16, &'static str),
    }

    /// A stand-in admin socket in `dir`: connection `n` (from 0) gets `answers[n]`, or the last one. Counts connections.
    fn server(dir: &tempfile::TempDir, answers: Vec<Answer>) -> (Admin, Arc<AtomicUsize>) {
        let path = dir.path().join("admin.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let seen = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let n = count.fetch_add(1, Ordering::SeqCst);
                let answer = answers[n.min(answers.len() - 1)];
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head = loop {
                        if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            break end + 4;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let Answer::Status(status, body) = answer else {
                        return;
                    };
                    let text = String::from_utf8_lossy(&request[..head]).to_ascii_lowercase();
                    let length: usize = text
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    while request.len() < head + length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                });
            }
        });
        (Admin::new(path), seen)
    }

    #[tokio::test]
    async fn a_request_closed_without_an_answer_goes_out_again() {
        let dir = tempfile::tempdir().unwrap();
        let (admin, seen) = server(&dir, vec![Answer::Close, Answer::Status(200, "")]);
        admin
            .patch_id("route-1", &serde_json::json!({"handle": []}))
            .await
            .unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_load_reset_before_its_body_was_read_goes_out_again() {
        let dir = tempfile::tempdir().unwrap();
        let (admin, seen) = server(&dir, vec![Answer::Close, Answer::Status(200, "")]);
        // Far more than the socket buffers hold: the close resets the connection while the body is still being sent.
        let config = serde_json::json!({"padding": "x".repeat(8 << 20)});
        admin.load(&config, false).await.unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_request_goes_out_at_most_three_times() {
        let dir = tempfile::tempdir().unwrap();
        let (admin, seen) = server(&dir, vec![Answer::Close]);
        let error = admin.metrics().await.unwrap_err();
        assert!(
            matches!(&error, AdminError::Unreachable(e) if e.contains("connection closed before message completed")),
            "{error}"
        );
        assert_eq!(seen.load(Ordering::SeqCst), ATTEMPTS);
    }

    #[tokio::test]
    async fn a_refusal_goes_out_once() {
        let dir = tempfile::tempdir().unwrap();
        let (admin, seen) = server(
            &dir,
            vec![Answer::Status(400, r#"{"error":"unknown object ID"}"#)],
        );
        let error = admin
            .patch_id("route-9", &serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, AdminError::Refused { status, message } if status.as_u16() == 400 && message == "unknown object ID"),
            "{error}"
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }
}

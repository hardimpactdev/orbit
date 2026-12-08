//! A small HTTP/1.1 client for Caddy's admin API on its Unix socket. One connection per request; Caddy answers each
//! change only once it has applied it (or rolled it back).

use std::path::{Path, PathBuf};
use std::time::Duration;

use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::UnixStream;

/// The longest Caddy may take to answer one admin request. A load provisions every app before it answers.
const ANSWER: Duration = Duration::from_secs(120);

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

    pub fn socket(&self) -> &Path {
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

    /// `GET /metrics`: Caddy's metrics in the Prometheus text format.
    pub async fn metrics(&self) -> Result<String, AdminError> {
        let body = self.send(Method::GET, "/metrics", None).await?;
        String::from_utf8(body.to_vec()).map_err(|e| AdminError::Unreachable(e.to_string()))
    }

    /// `GET /config/<path>` read as `T`.
    #[cfg(test)]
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
        tokio::time::timeout(ANSWER, self.exchange(method, path, body))
            .await
            .map_err(|_| {
                AdminError::Unreachable(format!("no answer within {}s", ANSWER.as_secs()))
            })?
    }

    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<(Vec<u8>, bool)>,
    ) -> Result<Bytes, AdminError> {
        let unreachable = |e: &dyn std::fmt::Display| {
            AdminError::Unreachable(format!("{}: {e}", self.socket.display()))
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
            None => Vec::new(),
        };
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| unreachable(&e))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| unreachable(&e))?;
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
        Err(AdminError::Refused { status, message })
    }
}

fn json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, AdminError> {
    serde_json::to_vec(value).map_err(|e| AdminError::Unreachable(e.to_string()))
}

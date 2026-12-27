//! Hardened outbound HTTP for Orbit.
//!
//! Every outbound `reqwest` client that Orbit builds starts from [`hardened_client`] or [`HardenedClient`]. The
//! client ignores host proxy variables, refuses redirects unless a caller opts in, makes no silent retries and has
//! explicit connect and read timeouts. Response bodies are read with [`read_bounded_bytes`], [`read_bounded_json`]
//! or [`read_bounded_stream`], which refuse a body over a byte limit before they buffer it.

use std::{error::Error, fmt, time::Duration};

use futures::{Stream, StreamExt as _};
use reqwest::{Certificate, Client, ClientBuilder, Response, redirect::Policy};
use serde::de::DeserializeOwned;

/// Installs the process-wide rustls crypto provider when none is installed yet.
///
/// The workspace builds `reqwest` without a provider of its own, and building a client without one panics.
pub fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Another thread may install the same provider first; either one serves.
        #[expect(
            deprecated,
            reason = "Orbit uses ring for every rustls client; aws-lc would add a C build"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// A `reqwest` client builder with Orbit's outbound hardening:
///
/// - the rustls crypto provider is installed,
/// - host proxy variables are ignored (`no_proxy`), so credentials never pass through a proxy,
/// - redirects are refused unless [`follow_https_redirects`](Self::follow_https_redirects) opts in,
/// - `reqwest` makes no silent retries,
/// - only HTTP/1.1 is spoken, whichever `reqwest` features another crate in the build turns on,
/// - the connect and read timeouts are explicit,
/// - an optional private root certificate replaces the built-in roots.
///
/// Callers add their own options, such as a total `timeout` or a `user_agent`, on the builder that
/// [`builder`](Self::builder) returns.
#[derive(Debug, Clone)]
pub struct HardenedClient {
    connect_timeout: Duration,
    read_timeout: Duration,
    redirects: Option<usize>,
    root: Option<Certificate>,
}

impl HardenedClient {
    /// A hardened client that waits at most `connect_timeout` to connect and `read_timeout` for each read.
    #[must_use]
    pub fn new(connect_timeout: Duration, read_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            read_timeout,
            redirects: None,
            root: None,
        }
    }

    /// Follows up to `max` redirects, to `https` URLs only.
    ///
    /// Use this only where a redirect is required. On a redirect to another host, `reqwest` drops the
    /// `Authorization`, `Cookie` and `Proxy-Authorization` headers, so a credential never reaches the new host.
    #[must_use]
    pub fn follow_https_redirects(mut self, max: usize) -> Self {
        self.redirects = Some(max);
        self
    }

    /// Trusts only `root`, for a private TLS endpoint such as an Orbit private route.
    #[must_use]
    pub fn root_certificate(mut self, root: Certificate) -> Self {
        self.root = Some(root);
        self
    }

    /// Applies the hardening to `builder`, for a transport that another library creates.
    pub fn apply(&self, builder: ClientBuilder) -> ClientBuilder {
        ensure_crypto_provider();
        let policy = match self.redirects {
            None => Policy::none(),
            Some(max) => Policy::custom(move |attempt| {
                if attempt.previous().len() > max {
                    attempt.error("too many redirects")
                } else if attempt.url().scheme() == "https" {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }),
        };
        let builder = builder
            .no_proxy()
            .redirect(policy)
            .retry(reqwest::retry::never())
            .http1_only()
            .connect_timeout(self.connect_timeout)
            .read_timeout(self.read_timeout);
        match &self.root {
            Some(root) => builder.tls_certs_only([root.clone()]),
            None => builder,
        }
    }

    /// A new client builder with the hardening applied.
    pub fn builder(&self) -> ClientBuilder {
        #[expect(
            clippy::disallowed_methods,
            reason = "orbit-http is the hardened wrapper around reqwest::Client::builder"
        )]
        let builder = Client::builder();
        self.apply(builder)
    }
}

/// A hardened client builder that refuses redirects. See [`HardenedClient`].
pub fn hardened_client(connect_timeout: Duration, read_timeout: Duration) -> ClientBuilder {
    HardenedClient::new(connect_timeout, read_timeout).builder()
}

/// Why a bounded body read failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum BodyError<E = reqwest::Error> {
    /// The body is larger than the limit. Only up to the limit was read.
    TooLarge {
        /// The limit in bytes.
        limit: usize,
    },
    /// The body could not be read.
    Transport(E),
    /// The body is not the expected JSON.
    Decode(serde_json::Error),
}

impl<E: fmt::Display> fmt::Display for BodyError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(f, "response body exceeds {limit} bytes"),
            Self::Transport(error) => write!(f, "response body could not be read: {error}"),
            Self::Decode(error) => write!(f, "response body is not valid JSON: {error}"),
        }
    }
}

impl<E: Error + 'static> Error for BodyError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TooLarge { .. } => None,
            Self::Transport(error) => Some(error),
            Self::Decode(error) => Some(error),
        }
    }
}

fn check_declared<E>(content_length: Option<u64>, limit: usize) -> Result<(), BodyError<E>> {
    match content_length {
        Some(length) if usize::try_from(length).map_or(true, |length| length > limit) => {
            Err(BodyError::TooLarge { limit })
        }
        _ => Ok(()),
    }
}

fn append<E>(body: &mut Vec<u8>, chunk: &[u8], limit: usize) -> Result<(), BodyError<E>> {
    if chunk.len() > limit - body.len() {
        return Err(BodyError::TooLarge { limit });
    }
    body.extend_from_slice(chunk);
    Ok(())
}

/// Reads the whole body of `response`, refusing one over `limit` bytes.
///
/// A `Content-Length` over the limit fails before any of the body is read. Without one, the read stops at the first
/// chunk that takes the body over the limit, so at most `limit` bytes are ever buffered.
///
/// # Errors
///
/// [`BodyError::TooLarge`] for a body over the limit, [`BodyError::Transport`] when the body cannot be read.
pub async fn read_bounded_bytes(
    mut response: Response,
    limit: usize,
) -> Result<Vec<u8>, BodyError> {
    check_declared(response.content_length(), limit)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(BodyError::Transport)? {
        append(&mut body, &chunk, limit)?;
    }
    Ok(body)
}

/// Reads and decodes the JSON body of `response`, refusing one over `limit` bytes. See [`read_bounded_bytes`].
///
/// # Errors
///
/// As [`read_bounded_bytes`], and [`BodyError::Decode`] when the body is not the expected JSON.
pub async fn read_bounded_json<T: DeserializeOwned>(
    response: Response,
    limit: usize,
) -> Result<T, BodyError> {
    let body = read_bounded_bytes(response, limit).await?;
    serde_json::from_slice(&body).map_err(BodyError::Decode)
}

/// Collects a body that arrives as a stream of chunks, refusing one over `limit` bytes. See [`read_bounded_bytes`].
///
/// Use it for a client that is not `reqwest`'s own, passing the declared `Content-Length` when the response has one.
///
/// # Errors
///
/// [`BodyError::TooLarge`] for a body over the limit, [`BodyError::Transport`] with the stream's error.
pub async fn read_bounded_stream<S, C, E>(
    content_length: Option<u64>,
    chunks: S,
    limit: usize,
) -> Result<Vec<u8>, BodyError<E>>
where
    S: Stream<Item = Result<C, E>>,
    C: AsRef<[u8]>,
{
    check_declared(content_length, limit)?;
    let mut chunks = std::pin::pin!(chunks);
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        append(
            &mut body,
            chunk.map_err(BodyError::Transport)?.as_ref(),
            limit,
        )?;
    }
    Ok(body)
}

#[cfg(test)]
mod tests;

//! The HTTP side of `wake.sock`: hold each visit while its Instance wakes, then proxy it to the Instance.
//!
//! Every visit to a sleeping Instance's site reaches this server (Caddy dials `wake.sock` from the site's upstream
//! file). The visit names its site by `Host`. Concurrent visits of one Instance share one wake ([`Waker`]); the first
//! visit's wake runs on its own task, so it finishes even when every visitor gave up. A development Instance's visit
//! waits until the wake ends; a production Instance's visit waits at most [`PROD_HOLD`], then gets `503` with
//! `Retry-After: 30` while the wake goes on. Once the Instance is awake the held visits go straight to its container;
//! every later visit goes there through Caddy, which the wake swapped back.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use orbit_http1_server::Limits;
use tokio::net::{TcpStream, UnixListener, UnixStream};

/// How long a production Instance's visit waits for its wake before it gets `503`.
pub const PROD_HOLD: Duration = Duration::from_secs(10);
/// The `Retry-After` of a production visit that waited [`PROD_HOLD`] in vain, in seconds.
pub const RETRY_AFTER: u64 = 30;

/// How a held visit waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// A development Instance: the visit waits until the Instance is awake.
    Dev,
    /// A production Instance: the visit waits at most [`PROD_HOLD`].
    Prod,
}

/// The Instance a visit's site serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub instance_id: u64,
    pub flavor: Flavor,
}

/// The node side of a wake.
pub trait Backend: Send + Sync + 'static {
    /// The Instance whose site serves request host `host` (without its port).
    fn resolve(&self, host: &str) -> BoxFuture<'_, Option<Target>>;
    /// Wakes Instance `instance_id` and swaps its sites back. Answers the container's `host:port` the held visits go
    /// to.
    fn wake(&self, instance_id: u64) -> BoxFuture<'static, Result<String, String>>;
}

type Wake = Shared<BoxFuture<'static, Result<String, String>>>;

enum Attempt {
    Running(Wake),
    Failed { retry_at: Instant, error: String },
}

/// One wake per Instance at a time, shared by every visit that arrives while it runs.
pub struct Waker<B> {
    backend: Arc<B>,
    attempts: Arc<Mutex<HashMap<u64, Attempt>>>,
}

impl<B: Backend> Waker<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            attempts: Arc::default(),
        }
    }

    /// Joins the current wake or starts one. A failed production wake waits 30 seconds before another attempt.
    pub(super) fn wake(
        &self,
        Target {
            instance_id,
            flavor,
        }: Target,
    ) -> Wake {
        let mut attempts = self.attempts.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        attempts.retain(|_, attempt| match attempt {
            Attempt::Running(_) => true,
            Attempt::Failed { retry_at, .. } => *retry_at > now,
        });
        if let Some(attempt) = attempts.get(&instance_id) {
            return match attempt {
                Attempt::Running(wake) => wake.clone(),
                Attempt::Failed { error, .. } => {
                    futures::future::ready(Err(error.clone())).boxed().shared()
                }
            };
        }
        let task = tokio::spawn(self.backend.wake(instance_id));
        let state = Arc::clone(&self.attempts);
        let task = tokio::spawn(async move {
            let result = task
                .await
                .unwrap_or_else(|_| Err("instance.wake_failed: the wake stopped".into()));
            let mut attempts = state.lock().unwrap_or_else(PoisonError::into_inner);
            attempts.remove(&instance_id);
            if let Err(error) = &result {
                tracing::warn!(instance = instance_id, %error, "local wake failed");
                if flavor == Flavor::Prod {
                    attempts.insert(
                        instance_id,
                        Attempt::Failed {
                            retry_at: Instant::now() + Duration::from_secs(RETRY_AFTER),
                            error: error.clone(),
                        },
                    );
                }
            }
            result
        });
        let wake = async move {
            task.await
                .unwrap_or_else(|_| Err("instance.wake_failed: the wake stopped".into()))
        }
        .boxed()
        .shared();
        attempts.insert(instance_id, Attempt::Running(wake.clone()));
        wake
    }
}

type Body = BoxBody<Bytes, hyper::Error>;

fn text(status: StatusCode, message: &str) -> Response<Body> {
    let mut response = Response::new(
        Full::new(Bytes::from(format!("{}\n", message.trim())))
            .map_err(|never: Infallible| match never {})
            .boxed(),
    );
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=UTF-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// `503` with `Retry-After`: the visitor tries again once the wake had time to end.
fn retry_later(message: &str) -> Response<Body> {
    let mut response = text(StatusCode::SERVICE_UNAVAILABLE, message);
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from(RETRY_AFTER));
    response
}

/// The request's host without a port.
fn host(request: &Request<Incoming>) -> Option<String> {
    let host = request.headers().get(header::HOST)?.to_str().ok()?;
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !name.ends_with(']') && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    };
    Some(host.to_ascii_lowercase())
}

/// Answers one visit: hold it while its Instance wakes, then proxy it there.
pub async fn handle<B: Backend>(
    waker: Arc<Waker<B>>,
    request: Request<Incoming>,
) -> Response<Body> {
    let deadline = Instant::now() + PROD_HOLD;
    let Some(host) = host(&request) else {
        return text(StatusCode::BAD_GATEWAY, "No Instance serves this host.");
    };
    let target = match tokio::time::timeout_at(deadline, waker.backend.resolve(&host)).await {
        Ok(Some(target)) => target,
        Ok(None) => return text(StatusCode::BAD_GATEWAY, "No Instance serves this host."),
        Err(_) => return retry_later("The Instance is unavailable. Try again shortly."),
    };
    let wake = waker.wake(target);
    let woken = match target.flavor {
        Flavor::Dev => wake.await,
        Flavor::Prod => match tokio::time::timeout_at(deadline, wake).await {
            Ok(result) => result,
            Err(_) => return retry_later("The Instance is waking. Try again shortly."),
        },
    };
    match woken {
        Ok(address) => proxy(&address, request, UPSTREAM).await,
        Err(_) if target.flavor == Flavor::Prod => {
            retry_later("The Instance could not wake. Try again shortly.")
        }
        Err(error) => {
            let code = error
                .split_once(':')
                .map_or(error.as_str(), |(code, _)| code);
            retry_later(&format!(
                "The Instance could not wake ({code}). Try again shortly."
            ))
        }
    }
}

/// How long a held visit's way to its woken container may take at each step.
#[derive(Debug, Clone, Copy)]
pub(super) struct Upstream {
    /// Opening the TCP connection.
    pub connect: Duration,
    /// The HTTP/1 handshake on it.
    pub handshake: Duration,
    /// Sending the request until the response's headers arrive; the body then streams without a deadline.
    pub response: Duration,
}

/// The [`Upstream`] steps of every proxied visit.
pub(super) const UPSTREAM: Upstream = Upstream {
    connect: Duration::from_secs(10),
    handshake: Duration::from_secs(10),
    response: Duration::from_secs(60),
};

/// `wake.sock`'s connections. Caddy reuses them for many visits, which each may wait for a wake, so only the request
/// headers have a deadline.
const LIMITS: Limits = Limits::new(512, Duration::from_secs(10));

/// Sends `request` to the container at `address` and streams its answer back: `502` when the container cannot be
/// reached, `504` when it does not answer within [`Upstream::response`].
pub(super) async fn proxy<B>(address: &str, request: Request<B>, limits: Upstream) -> Response<Body>
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let unreachable = |e: &dyn std::fmt::Display| {
        tracing::warn!(%address, error = %e, "proxy a woken visit");
        text(
            StatusCode::BAD_GATEWAY,
            "The Instance woke but did not answer.",
        )
    };
    let stream = match tokio::time::timeout(limits.connect, TcpStream::connect(address)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return unreachable(&e),
        Err(_) => return unreachable(&"connect timed out"),
    };
    let handshake = hyper::client::conn::http1::handshake(TokioIo::new(stream));
    let (mut sender, connection) = match tokio::time::timeout(limits.handshake, handshake).await {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => return unreachable(&e),
        Err(_) => return unreachable(&"handshake timed out"),
    };
    tokio::spawn(connection);
    match tokio::time::timeout(limits.response, sender.send_request(request)).await {
        Ok(Ok(response)) => response.map(BodyExt::boxed),
        Ok(Err(e)) => unreachable(&e),
        Err(_) => {
            tracing::warn!(%address, "a woken visit's container did not answer in time");
            text(
                StatusCode::GATEWAY_TIMEOUT,
                "The Instance woke but did not answer in time.",
            )
        }
    }
}

/// Serves `listener` until it fails, HTTP/1.1 as Caddy speaks it to an upstream. Every visit from the public internet
/// reaches this socket, so it runs under the shared accept loop's guards: transient `accept` errors back off, at most
/// [`LIMITS`] connections are served at once and a client must send its headers in time.
pub async fn serve<B: Backend>(
    listener: UnixListener,
    waker: Arc<Waker<B>>,
) -> std::io::Result<()> {
    orbit_http1_server::serve(
        listener,
        LIMITS,
        |_: &UnixStream, _: &_| Some(()),
        |()| {
            let waker = Arc::clone(&waker);
            hyper::service::service_fn(move |request| {
                let waker = Arc::clone(&waker);
                async move { Ok::<_, Infallible>(handle(waker, request).await) }
            })
        },
        std::future::pending(),
    )
    .await
}

#[cfg(test)]
mod tests;

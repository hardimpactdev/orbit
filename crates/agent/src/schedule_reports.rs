//! Ended Schedule runs, as the Instance containers report them, for the Gateway's run records (Orbit's
//! `schedule:complete`).
//!
//! Each container's reporter ([`crate::executor::schedules::reporter`]) posts its held records to `reports.sock` as they land.
//! [`serve`] names the container by the caller's cgroup, queues each run on the node ([`runs::accept`]) and answers what
//! it now holds. [`deliver`] sends the queue to the Gateway on `<prefix>.agent.<node>.schedule_runs` and keeps each run
//! until the Gateway answers `ok`; the Gateway keeps a run it already holds once.
//!
//! The agent never execs into a container for this. It sends when a report arrives or the agent starts; only a send that
//! failed is tried again, after a pause that doubles up to five minutes, while undelivered runs remain.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Bytes, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use orbit_proto::{ScheduleRunReply, subject};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, Semaphore};

use crate::executor::roles::Settings;
use crate::executor::schedules::{
    reporter,
    runs::{self, Caller, Ended},
};

/// How long one connection may take.
const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CONNECTIONS: usize = 32;
/// A report holds at most one line per Schedule of the container, each well under 128 bytes.
const MAX_REPORT: usize = runs::MAX_REPORT_LINES * 128;
/// How long the Gateway may take to answer one run.
const REPLY: Duration = Duration::from_secs(10);
/// The first and the longest pause before a failed send is tried again.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// Makes the report socket in its folder, which every Instance container mounts.
pub fn bind(prefix: &str) -> std::io::Result<UnixListener> {
    crate::wake::bind(&reporter::socket(prefix))
}

/// Answers reports until the listener fails; each queued run wakes [`deliver`].
pub async fn serve(
    listener: UnixListener,
    settings: Settings,
    queued: Arc<Notify>,
) -> anyhow::Result<()> {
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let settings = Arc::new(settings);
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let caller = crate::peer::cgroup(&stream)
            .as_deref()
            .and_then(crate::peer::top_level)
            .and_then(|root| runs::caller(&settings, root));
        let settings = Arc::clone(&settings);
        let queued = Arc::clone(&queued);
        tokio::spawn(async move {
            let _permit = permit;
            serve_connection(stream, caller, |caller, report| {
                let settings = Arc::clone(&settings);
                let queued = Arc::clone(&queued);
                async move {
                    let held = tokio::task::spawn_blocking(move || {
                        runs::accept(&settings, &caller, &report)
                    })
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|held| held);
                    if !matches!(&held, Ok(held) if held.is_empty()) {
                        queued.notify_one();
                    }
                    held
                }
            })
            .await;
        });
    }
}

/// Serves one connection from `caller` (none when the peer is no Instance container of this node).
pub(crate) async fn serve_connection<F, A>(stream: UnixStream, caller: Option<Caller>, accept: A)
where
    A: Fn(Caller, String) -> F,
    F: Future<Output = Result<String, String>>,
{
    let service = service_fn(|request| async {
        Ok::<_, std::convert::Infallible>(respond(caller.clone(), request, &accept).await)
    });
    let _ = tokio::time::timeout(
        TIMEOUT,
        http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service),
    )
    .await;
}

async fn respond<B, F, A>(
    caller: Option<Caller>,
    request: Request<B>,
    accept: &A,
) -> Response<Full<Bytes>>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    A: Fn(Caller, String) -> F,
    F: Future<Output = Result<String, String>>,
{
    let Some(caller) = caller else {
        return response(StatusCode::FORBIDDEN, Bytes::new());
    };
    if request.method() != Method::POST
        || request.uri().path_and_query().map(|uri| uri.as_str()) != Some("/runs")
    {
        return response(StatusCode::NOT_FOUND, Bytes::new());
    }
    let Ok(body) = Limited::new(request.into_body(), MAX_REPORT)
        .collect()
        .await
    else {
        return response(StatusCode::PAYLOAD_TOO_LARGE, Bytes::new());
    };
    let Ok(report) = String::from_utf8(body.to_bytes().to_vec()) else {
        return response(StatusCode::BAD_REQUEST, Bytes::new());
    };
    let container = caller.container.clone();
    match accept(caller, report).await {
        Ok(held) => response(StatusCode::OK, held.into()),
        Err(error) => {
            tracing::warn!(%error, %container, "queue Schedule runs");
            response(StatusCode::SERVICE_UNAVAILABLE, Bytes::new())
        }
    }
}

fn response(status: StatusCode, body: Bytes) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response
}

/// Sends the queued runs to the Gateway now, then each time a report queues more. A send that failed is tried again
/// after [`RETRY_FIRST`], doubling to [`RETRY_MAX`], or sooner when a report arrives.
pub async fn deliver(
    client: async_nats::Client,
    prefix: String,
    node: String,
    settings: Settings,
    queued: Arc<Notify>,
) {
    let subject = subject::schedule_runs(&prefix, &node);
    let mut retry = RETRY_FIRST;
    loop {
        if send_queue(&client, &subject, &settings).await {
            retry = RETRY_FIRST;
            queued.notified().await;
        } else {
            tokio::select! {
                () = queued.notified() => {}
                () = tokio::time::sleep(retry) => {}
            }
            retry = (retry * 2).min(RETRY_MAX);
        }
    }
}

/// Whether the Gateway now holds every queued run.
async fn send_queue(client: &async_nats::Client, subject: &str, settings: &Settings) -> bool {
    let read = settings.effective();
    let pending = match tokio::task::spawn_blocking(move || runs::pending(&read)).await {
        Ok(Ok(pending)) => pending,
        Ok(Err(error)) => {
            tracing::warn!(%error, "read Schedule run queue");
            return false;
        }
        Err(error) => {
            tracing::warn!(%error, "Schedule run queue read stopped");
            return false;
        }
    };
    let mut all = true;
    for ended in pending {
        if !report(client, subject, &ended).await {
            all = false;
            continue;
        }
        let id = ended.run.schedule_id.clone();
        match tokio::task::spawn_blocking(move || runs::acknowledge(&ended)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                all = false;
                tracing::warn!(%error, schedule = %id, "remove reported Schedule run");
            }
            Err(error) => {
                all = false;
                tracing::warn!(%error, schedule = %id, "remove reported Schedule run");
            }
        }
    }
    all
}

/// Whether the Gateway holds the run.
async fn report(client: &async_nats::Client, subject: &str, e: &Ended) -> bool {
    let payload = match serde_json::to_vec(&e.run) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(%err, "encode Schedule run");
            return false;
        }
    };
    let reply =
        tokio::time::timeout(REPLY, client.request(subject.to_owned(), payload.into())).await;
    match reply {
        Ok(Ok(msg)) => match serde_json::from_slice::<ScheduleRunReply>(&msg.payload) {
            Ok(r) => r.ok,
            Err(err) => {
                tracing::warn!(%err, "bad Schedule run reply");
                false
            }
        },
        Ok(Err(err)) => {
            tracing::debug!(%err, schedule = %e.run.schedule_id, "Schedule run report not answered");
            false
        }
        Err(_) => {
            tracing::debug!(schedule = %e.run.schedule_id, "Schedule run report timed out");
            false
        }
    }
}

#[cfg(test)]
mod tests;

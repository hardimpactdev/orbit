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

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
use orbit_http1_server::Limits;
use orbit_proto::{ScheduleRunReply, subject};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::executor::roles::Settings;
use crate::executor::schedules::{
    reporter,
    runs::{self, Caller, Ended},
};

/// One request per connection, which may take 12 seconds in all and 5 to send its headers.
const LIMITS: Limits = Limits::new(32, Duration::from_secs(5))
    .connection_timeout(Duration::from_secs(12))
    .one_request_per_connection();
/// A report holds at most one line per Schedule of the container, each well under 128 bytes.
const MAX_REPORT: usize = runs::MAX_REPORT_LINES * 128;
/// How long the Gateway may take to answer one run.
const REPLY: Duration = Duration::from_secs(10);
/// The first and the longest pause before a failed send is tried again.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// Makes the report socket in its folder, which every Instance container mounts.
pub fn bind(prefix: &str) -> std::io::Result<UnixListener> {
    crate::wake::bind_container_socket(&reporter::socket(prefix))
}

/// Answers reports until the listener fails; each queued run wakes [`deliver`]. Only an Instance container of this
/// node gets a connection slot.
pub async fn serve(
    listener: UnixListener,
    settings: Settings,
    queued: Arc<Notify>,
) -> anyhow::Result<()> {
    let settings = Arc::new(settings);
    orbit_http1_server::serve(
        listener,
        LIMITS,
        |stream: &UnixStream, _: &_| {
            crate::peer::cgroup(stream)
                .as_deref()
                .and_then(crate::peer::top_level)
                .and_then(|root| runs::caller(&settings, root))
        },
        |caller| {
            let settings = Arc::clone(&settings);
            let queued = Arc::clone(&queued);
            service_fn(move |request| {
                let (settings, queued, caller) =
                    (Arc::clone(&settings), Arc::clone(&queued), caller.clone());
                async move {
                    let accept = |caller, report| {
                        queue(Arc::clone(&settings), Arc::clone(&queued), caller, report)
                    };
                    Ok::<_, Infallible>(respond(Some(caller), request, &accept).await)
                }
            })
        },
        std::future::pending(),
    )
    .await?;
    Ok(())
}

/// Queues the runs `caller` reported and answers what the node now holds of them.
async fn queue(
    settings: Arc<Settings>,
    queued: Arc<Notify>,
    caller: Caller,
    report: String,
) -> Result<String, String> {
    let held = tokio::task::spawn_blocking(move || runs::accept(&settings, &caller, &report))
        .await
        .map_err(|error| error.to_string())
        .and_then(|held| held);
    if !matches!(&held, Ok(held) if held.is_empty()) {
        queued.notify_one();
    }
    held
}

/// Serves one connection from `caller` (none when the peer is no Instance container of this node) under the same
/// limits as [`serve`], for tests.
#[cfg(test)]
pub(crate) async fn serve_connection<F, A>(stream: UnixStream, caller: Option<Caller>, accept: A)
where
    A: Fn(Caller, String) -> F,
    F: Future<Output = Result<String, String>>,
{
    let service = service_fn(|request| async {
        Ok::<_, Infallible>(respond(caller.clone(), request, &accept).await)
    });
    let _ = orbit_http1_server::serve_connection(stream, &LIMITS, service).await;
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

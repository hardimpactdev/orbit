//! Serves a node-local Unix socket for development Instance GitHub credentials.

use std::{future::Future, io, sync::Arc, time::Duration};

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Bytes, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use orbit_proto::{github_credentials as wire, seal::SealKey, subject};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::Semaphore,
};

use crate::executor::{Context, instance};

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_CONNECTIONS: usize = 32;
// The owner and repository each fit in 100 bytes, with a slash and optional .git.
const MAX_REPOSITORY_PATH: usize = 205;

pub fn bind(prefix: &str) -> io::Result<UnixListener> {
    crate::wake::bind(&format!(
        "{}/{}",
        instance::github::host_directory(prefix),
        instance::github::SOCKET_NAME
    ))
}

pub async fn run(
    listener: UnixListener,
    ctx: Arc<Context>,
    key: Arc<SealKey>,
) -> anyhow::Result<()> {
    let cgroup = format!("lxc.payload.{}_instance-", instance::project(&ctx.roles));
    let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let caller = peer_instance(&stream, &cgroup);
        let ctx = Arc::clone(&ctx);
        let key = Arc::clone(&key);
        tokio::spawn(async move {
            let _permit = permit;
            serve_connection(stream, caller, |request| relay(&ctx, &key, request)).await;
        });
    }
}

pub(crate) async fn serve_connection<F: Future<Output = Credential>>(
    stream: UnixStream,
    caller: Option<u64>,
    relay: impl Fn(wire::Request) -> F,
) {
    let service = service_fn(|request| async {
        Ok::<_, std::convert::Infallible>(respond(caller, request, &relay).await)
    });
    let _ = tokio::time::timeout(
        TIMEOUT,
        http1::Builder::new()
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service),
    )
    .await;
}

/// The development Instance the peer runs in, by the cgroup the kernel names for it.
fn peer_instance(stream: &UnixStream, cgroup: &str) -> Option<u64> {
    instance_from_cgroup(&crate::peer::cgroup(stream)?, cgroup)
}

fn instance_from_cgroup(membership: &str, cgroup: &str) -> Option<u64> {
    let root = crate::peer::top_level(membership)?;
    let suffix = root.strip_prefix(cgroup)?;
    let id = suffix.parse::<u64>().ok()?;
    (id != 0 && suffix == id.to_string()).then_some(id)
}

pub(crate) enum Credential {
    Token(String),
    Denied,
    Unavailable,
}

async fn relay(ctx: &Context, key: &SealKey, request: wire::Request) -> Credential {
    let Some(nats) = &ctx.nats else {
        return Credential::Unavailable;
    };
    let Ok(payload) = serde_json::to_vec(&request) else {
        return Credential::Unavailable;
    };
    let mut headers = async_nats::HeaderMap::new();
    headers.insert(wire::REQUEST_HEADER, wire::VERSION);
    let response = nats
        .client
        .request_with_headers(
            subject::object_read(&ctx.subject_prefix, &ctx.node),
            headers,
            payload.into(),
        )
        .await;
    let Ok(message) = response else {
        return Credential::Unavailable;
    };
    if !message.headers.as_ref().is_some_and(|headers| {
        headers
            .get(wire::REQUEST_HEADER)
            .is_some_and(|version| version.as_str() == wire::VERSION)
    }) {
        return Credential::Unavailable;
    }
    match serde_json::from_slice(&message.payload) {
        Ok(wire::Reply::SealedToken(sealed)) => key
            .open_sealed(&sealed)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .map(Credential::Token)
            .unwrap_or(Credential::Unavailable),
        Ok(wire::Reply::Denied) => Credential::Denied,
        _ => Credential::Unavailable,
    }
}

async fn respond<B, F: Future<Output = Credential>>(
    caller: Option<u64>,
    request: Request<B>,
    relay: impl FnOnce(wire::Request) -> F,
) -> Response<Full<Bytes>>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let Some(instance_id) = caller else {
        return response(StatusCode::FORBIDDEN, Bytes::new());
    };
    let git = match (
        request.method(),
        request.uri().path_and_query().map(|uri| uri.as_str()),
    ) {
        (&Method::POST, Some("/git")) => true,
        (&Method::POST, Some("/gh")) => false,
        _ => return response(StatusCode::NOT_FOUND, Bytes::new()),
    };
    let body = Limited::new(request.into_body(), MAX_REPOSITORY_PATH)
        .collect()
        .await;
    let Ok(body) = body else {
        return response(StatusCode::BAD_REQUEST, Bytes::new());
    };
    let bytes = body.to_bytes();
    let repository_path = match (git, std::str::from_utf8(&bytes)) {
        (true, Ok(path)) if !path.is_empty() => Some(path.to_owned()),
        (false, Ok("")) => None,
        _ => return response(StatusCode::BAD_REQUEST, Bytes::new()),
    };
    match relay(wire::Request {
        instance_id,
        repository_path,
    })
    .await
    {
        Credential::Token(token) if wire::valid_token(&token) => {
            response(StatusCode::OK, token.into())
        }
        Credential::Denied => response(StatusCode::FORBIDDEN, Bytes::new()),
        _ => response(StatusCode::SERVICE_UNAVAILABLE, Bytes::new()),
    }
}

fn response(status: StatusCode, body: Bytes) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        hyper::header::CACHE_CONTROL,
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unrelated_process_is_no_instance() {
        let (server, _peer) = UnixStream::pair().unwrap();
        assert_eq!(peer_instance(&server, "lxc.payload.test-instance-"), None);
    }

    #[test]
    fn only_a_top_level_dev_instance_cgroup_identifies_the_caller() {
        let matches =
            |cgroup| instance_from_cgroup(cgroup, "lxc.payload.orbit-instances_instance-");
        assert_eq!(
            matches("0::/lxc.payload.orbit-instances_instance-42/user.slice"),
            Some(42)
        );
        assert_eq!(
            matches("0::/lxc.payload.other_instance-42/user.slice"),
            None
        );
        assert_eq!(
            matches("0::/user.slice/lxc.payload.orbit-instances_instance-42"),
            None
        );
        assert_eq!(
            matches("0::/lxc.payload.orbit-instances_instance-042"),
            None
        );
    }
}

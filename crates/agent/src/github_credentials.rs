//! Serves a node-local Unix socket for development Instance GitHub credentials.

use std::{
    convert::Infallible,
    fs::{self, File},
    future::Future,
    io,
    os::{
        fd::{AsRawFd as _, FromRawFd as _},
        unix::fs::MetadataExt as _,
    },
    path::Path,
    sync::Arc,
    time::Duration,
};

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
use orbit_ai_forwarder::ANSWER;
use orbit_http1_server::Limits;
use orbit_proto::{ask, github_credentials as wire, seal::SealKey};
use tokio::net::{UnixListener, UnixStream};

use crate::executor::roles::Settings;
use crate::executor::{Context, instance};

/// One request per connection, which may take 12 seconds in all and 5 to send its headers.
const LIMITS: Limits = Limits::new(32, Duration::from_secs(5))
    .connection_timeout(Duration::from_secs(12))
    .one_request_per_connection();
// The owner and repository each fit in 100 bytes, with a slash and optional .git.
const MAX_REPOSITORY_PATH: usize = 205;

pub fn bind(prefix: &str) -> io::Result<UnixListener> {
    crate::wake::bind_container_socket(&format!(
        "{}/{}",
        instance::github::host_directory(prefix),
        instance::github::SOCKET_NAME
    ))
}

/// Answers credential requests until the listener fails. Only an Instance's agent user gets a connection slot.
pub async fn run(
    listener: UnixListener,
    ctx: Arc<Context>,
    key: Arc<SealKey>,
) -> anyhow::Result<()> {
    orbit_http1_server::serve(
        listener,
        LIMITS,
        |stream: &UnixStream, _: &_| peer_instance(stream, &ctx.roles),
        |caller| {
            let ctx = Arc::clone(&ctx);
            let key = Arc::clone(&key);
            service_fn(move |request| {
                let ctx = Arc::clone(&ctx);
                let key = Arc::clone(&key);
                async move {
                    Ok::<_, Infallible>(
                        respond(caller, request, |request| relay(&ctx, &key, request)).await,
                    )
                }
            })
        },
        std::future::pending(),
    )
    .await?;
    Ok(())
}

/// Serves one connection from `caller` under the same limits as [`run`], for tests.
#[cfg(test)]
pub(crate) async fn serve_connection<F: Future<Output = Credential>>(
    stream: UnixStream,
    caller: u64,
    relay: impl Fn(wire::Request) -> F,
) {
    let service =
        service_fn(|request| async { Ok::<_, Infallible>(respond(caller, request, &relay).await) });
    let _ = orbit_http1_server::serve_connection(stream, &LIMITS, service).await;
}

/// The development Instance the peer runs in as its designated agent user.
fn peer_instance(stream: &UnixStream, settings: &Settings) -> Option<u64> {
    crate::peer::inspect(stream, |uid, proc| {
        let membership = fs::read_to_string(proc.join("cgroup")).ok()?;
        let id = instance_from_cgroup(&membership, settings)?;
        let map = container_uid_map(proc)?;
        agent_peer(uid, &map).then_some(id)
    })
}

/// Incus creates the Instance's user namespace directly under the node's. A process in a
/// nested namespace can choose its own UID mapping, so that namespace cannot identify agent.
fn container_uid_map(proc: &Path) -> Option<String> {
    let map = fs::read_to_string(proc.join("uid_map")).ok()?;
    let namespace = File::open(proc.join("ns/user")).ok()?;
    // SAFETY: namespace is a live nsfs descriptor and NS_GET_PARENT has no argument.
    let parent = unsafe { libc::ioctl(namespace.as_raw_fd(), libc::NS_GET_PARENT) };
    if parent < 0 {
        return None;
    }
    // SAFETY: NS_GET_PARENT returned a fresh descriptor on success.
    let parent = unsafe { File::from_raw_fd(parent) }.metadata().ok()?;
    let node = fs::metadata("/proc/self/ns/user").ok()?;
    (parent.dev() == node.dev() && parent.ino() == node.ino()).then_some(map)
}

fn agent_peer(uid: u32, map: &str) -> bool {
    map.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace().map(str::parse::<u32>);
        let (Some(Ok(guest)), Some(Ok(host)), Some(Ok(count)), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        instance::AGENT_UID
            .checked_sub(guest)
            .filter(|offset| *offset < count)
            .and_then(|offset| host.checked_add(offset))
            == Some(uid)
    })
}

fn instance_from_cgroup(membership: &str, settings: &Settings) -> Option<u64> {
    let root = crate::peer::top_level(membership)?.strip_prefix("lxc.payload.")?;
    let (project, suffix) = root.rsplit_once("_instance-")?;
    let id = suffix.parse::<u64>().ok()?;
    (id != 0
        && suffix == id.to_string()
        && instance::dev_projects(settings)
            .iter()
            .any(|p| p == project))
    .then_some(id)
}

pub(crate) enum Credential {
    Token(String),
    Denied,
    Unavailable,
}

async fn relay(ctx: &Context, key: &SealKey, request: wire::Request) -> Credential {
    let Some(link) = &ctx.link else {
        return Credential::Unavailable;
    };
    let Ok(payload) = serde_json::to_vec(&request) else {
        return Credential::Unavailable;
    };
    let answer = link.uplink.ask(ask::GITHUB_CREDENTIAL, payload, ANSWER);
    let Ok(answer) = answer.await else {
        return Credential::Unavailable;
    };
    match serde_json::from_slice(&answer) {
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
    instance_id: u64,
    request: Request<B>,
    relay: impl FnOnce(wire::Request) -> F,
) -> Response<Full<Bytes>>
where
    B: hyper::body::Body<Data = Bytes>,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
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

    /// Over the message bus: the token comes sealed to the node, each refusal stays what it is, and none of it is logged.
    #[tokio::test]
    async fn github_credentials_are_relayed_over_the_bus_and_stay_secret() {
        use crate::test_bus::{Line, logs};
        use orbit_bus_proto::Refusal;

        const TOKEN: &str = "ghs_synthetic_hunter2";
        let (log, _logging) = logs();
        let mut line = Line::start().await;
        let key = SealKey::generate();
        let public = key.public();
        let answer = move |request: &[u8]| {
            let request: wire::Request = serde_json::from_slice(request).unwrap();
            let sealed = |to: &str| orbit_proto::seal::seal(to, TOKEN.as_bytes()).unwrap();
            let reply = match request.instance_id {
                1 => wire::Reply::SealedToken(sealed(&public)),
                2 => wire::Reply::Denied,
                3 => wire::Reply::Unavailable,
                4 => wire::Reply::SealedToken(sealed(&SealKey::generate().public())),
                _ => return Err(Refusal::new("hub.not_ready", "synthetic")),
            };
            Ok(serde_json::to_vec(&reply).unwrap())
        };
        line.answer(ask::GITHUB_CREDENTIAL, answer).await;
        let mut ctx = crate::executor::tests::ctx();
        ctx.link = Some(crate::executor::Link {
            uplink: line.uplink(),
            runtime: tokio::runtime::Handle::current(),
        });
        let mut answers = Vec::new();
        for instance_id in 1..=5 {
            let request = wire::Request {
                instance_id,
                repository_path: Some("acme/shop".into()),
            };
            answers.push(match relay(&ctx, &key, request).await {
                Credential::Token(token) => token,
                Credential::Denied => "denied".into(),
                Credential::Unavailable => "unavailable".into(),
            });
        }
        let gone = "unavailable";
        assert_eq!(answers, [TOKEN, "denied", gone, gone, gone]);
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert!(
            !logged.is_empty() && !logged.contains("hunter2"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn an_unrelated_process_is_no_instance() {
        let (server, _peer) = UnixStream::pair().unwrap();
        let roles = crate::executor::roles::tests::settings("orbit-test");
        assert_eq!(peer_instance(&server, &roles), None);
    }

    #[test]
    fn only_the_mapped_agent_uid_can_request_credentials() {
        let map = "0 1065536 1000\n1000 2000000 2000\n";
        assert!(agent_peer(2_001_750, map));
        assert!(!agent_peer(1_065_569, map), "www-data");
        assert!(!agent_peer(1_065_536, map), "container root");
        assert!(!agent_peer(instance::AGENT_UID, map), "unmapped host UID");
        assert!(!agent_peer(2_001_750, "0 2000000 2750\n"), "no mapping");
    }

    #[test]
    fn only_a_top_level_dev_instance_cgroup_identifies_the_caller() {
        let mut roles = crate::executor::roles::tests::settings("orbit");
        let dir = tempfile::tempdir().unwrap();
        roles.state = dir.path().to_str().unwrap().into();
        let matches = |cgroup| instance_from_cgroup(cgroup, &roles);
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

    #[test]
    fn credential_peers_follow_the_persisted_project_after_startup() {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = crate::executor::roles::tests::settings("orbit");
        roles.state = dir.path().to_str().unwrap().into();
        let matches = |cgroup| instance_from_cgroup(cgroup, &roles);
        let default = "0::/lxc.payload.orbit-instances_instance-42/user.slice";
        let configured = "0::/lxc.payload.alt-instances_instance-42/user.slice";
        assert_eq!(matches(default), Some(42));
        assert_eq!(matches(configured), None);
        roles
            .save_role_settings(&orbit_proto::RoleSettings {
                instance_project: Some("alt-instances".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(matches(configured), Some(42));
        assert_eq!(matches(default), None);
    }
}

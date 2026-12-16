//! Links from this environment to others (peers), and the calls agents make through them.
//! Reference: `apps/server/src/peer/PeerLinks.ts`, `PeerMcpClient.ts` and
//! `PeerLinkRequests.ts`.
//!
//! Linking signs this environment in to the peer's `/mcp` as an outside agent with a pairing
//! code from the peer: MCP OAuth (register, a `pairing-code` decision, the code exchange),
//! without a browser. The peer's token goes to the T3 secret store (`peer-link-<hex>`); the
//! rest of each link to `peer-links.json` (0600), at most [`MAX_LINKS`]. A forwarded tool call
//! opens one MCP session per peer and address and reuses it (at most [`MAX_SESSIONS`]).
//!
//! Requests go out through `crate::services::http_client` (`laravel::http::client::Client`),
//! sharing a connection pool across peer MCP calls while never following redirects
//! (`Policy::none()`) so only the origin checked here may receive a pairing code or a token.
//!
//! Orbit authorizes every outbound call ([`OrbitAccess`]). Each call, a delegate, a forwarded
//! tool and a remote task's follower alike, asks the Gateway for this Node's held session on
//! the target (`GET /environments/{id}/session`), checks that the address answers as that
//! environment, and sends that bearer only. Callers that overlap one Gateway read share its
//! result, a failure included; once the read ends, the next call reads again. Nothing is
//! kept: a completed read never authorizes a later call. A call refused with 401 reads Orbit
//! once more and tries once more.
//!
//! A stored link is a record only. Its token is never sent: not by a call, a listing, a
//! preflight or upkeep. Without Orbit, or when Orbit refuses, nothing goes to the target.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use conn_engine::{BoxFuture, Engine};
use conn_mcp::{LinkInfo, PeerCall, PeerFailure, Peers};
use conn_source_control::Secret;
use conn_support::{base64, ids::encode_component as enc, time::iso_from_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::task::JoinSet;

use conn_gateway_api::held_session::{self, HoldError};

use crate::{
    environment::Environment,
    orbit_link::{HeldReadError, OrbitAccess, OrbitEnvironment},
    services::http_client::{self, HttpError, HttpRequest, HttpResponse, Method},
};

/// Where a link's sign-in redirects. Nothing listens there: the code comes back in the answer.
const LINK_REDIRECT_URI: &str = "http://127.0.0.1/t3code-peer-link";
/// The only MCP protocol version a T3 Code `/mcp` registers.
const PROTOCOL_VERSION: &str = "2025-06-18";
const SENDER_TITLE_MAX_CHARS: usize = 200;
/// Links kept at once. Each is a row and a token; a user links a handful of machines.
pub const MAX_LINKS: usize = 256;
/// Descriptor probes in flight at once, across every link and call. Every address supplied is
/// probed (`PeerLinks.link`); this bounds how many at once.
const MAX_PROBES: usize = 16;
/// MCP sessions kept open to peers, one per peer and address.
const MAX_SESSIONS: usize = 64;
/// How long a listing waits on a link's addresses.
const LIST_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// A forwarded tool call may wait as long as an agent's own call (`TOOL_TIMEOUT_SECS`).
const CALL_TIMEOUT: Duration = Duration::from_secs(conn_mcp::TOOL_TIMEOUT_SECS);
const FILE: &str = "peer-links.json";
/// One link card answered at a time; other cards go on while a slow peer holds one.
const MAX_ANSWERING: usize = 256;
/// How long a listing waits on the Orbit Gateway before it lists stored links alone.
const ORBIT_LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a server not yet registered with Orbit checks again.
const ORBIT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

const LINKED_ENVIRONMENTS_OFF_THERE: &str =
    "The linked environment has Linked environments turned off. Turn it on in its Settings → Labs.";
const STOPPED_ANSWERING: &str = "The linked environment stopped answering.";

/// `PeerLinkError`: why linking or calling a peer failed, in words a user can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerLinkError {
    pub reason: &'static str,
    pub message: String,
}

impl PeerLinkError {
    pub(crate) fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    pub fn to_contract(&self) -> Value {
        json!({"_tag": "PeerLinkError", "reason": self.reason, "message": self.message})
    }
}

fn storage(error: impl std::fmt::Display) -> PeerLinkError {
    eprintln!("conn-server: peer link storage failed: {error}");
    PeerLinkError::new(
        "storage",
        "Linked environments could not be read or saved here. The server log has details.",
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    environment_id: String,
    secret_name: String,
    label: String,
    urls: Vec<String>,
    access: String,
    linked_at_ms: u64,
    expires_at_ms: u64,
    last_reached_at_ms: Option<u64>,
    last_error: Option<String>,
}

impl Row {
    fn expired(&self, now: u64) -> bool {
        self.expires_at_ms <= now
    }

    fn to_link(&self) -> Value {
        json!({
            "environmentId": self.environment_id,
            "label": self.label,
            "urls": self.urls,
            "access": self.access,
            "linkedAt": iso_from_ms(self.linked_at_ms),
            "expiresAt": iso_from_ms(self.expires_at_ms),
            "lastReachedAt": self.last_reached_at_ms.map(iso_from_ms),
            "lastError": self.last_error,
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct LinksFile {
    version: u32,
    links: Vec<Row>,
}

/// `PeerLinkCreateInput`, after the method table's decode.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkInput {
    pub url: String,
    #[serde(default)]
    pub alternate_urls: Option<Vec<String>>,
    pub pairing_code: String,
    pub access: String,
    #[serde(default)]
    pub expected_environment_id: Option<String>,
    #[serde(default)]
    pub expected_label: Option<String>,
}

/// A way in that Orbit authorized for one call: where the peer answers and the token to
/// send there.
#[derive(Clone)]
struct Resolved {
    url: String,
    token: Secret,
    /// When the token ends; it is never sent after that.
    expires_at_ms: u64,
}

impl Resolved {
    fn live(&self) -> bool {
        self.expires_at_ms > now_ms()
    }
}

/// An Orbit held session, checked against the environment's descriptor.
#[derive(Clone, Debug)]
struct Held {
    url: String,
    token: Secret,
    expires_at_ms: u64,
}

impl Held {
    fn resolved(&self) -> Resolved {
        Resolved {
            url: self.url.clone(),
            token: self.token.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }
}

pub struct PeerLinks {
    environment: Arc<Environment>,
    engine: Arc<dyn Engine>,
    file: PathBuf,
    secrets_dir: PathBuf,
    /// Serializes changes to the file; reads take it too, so a read never sees half a write.
    disk: tokio::sync::Mutex<()>,
    /// MCP sessions open to peers, by environment and address, each with the bearer that
    /// opened it: a session is used only with that bearer.
    sessions: Mutex<HashMap<String, (Secret, String)>>,
    answering: Mutex<HashSet<String>>,
    probes: Arc<tokio::sync::Semaphore>,
    /// The Orbit Gateway, on a server Orbit may serve; `None` stands alone.
    orbit: Option<OrbitAccess>,
    /// Orbit serves this server: configured from the start, or registered since.
    orbit_on: AtomicBool,
    /// The Gateway read in flight per environment: every caller that comes while it runs gets
    /// its result, a failure included. The slot goes when the read ends or its caller goes, so
    /// a caller after that reads again.
    fetching: Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<ReadEnd>>>>,
}

/// One Gateway read's end, shared with every caller that waited on it.
type Fetched = Result<Held, PeerLinkError>;

/// What a shared Gateway read hands its waiters.
#[derive(Clone, Debug)]
struct ReadEnd {
    fetched: Fetched,
    /// The read ran out of its caller's time. A waiter with time of its own left reads again
    /// rather than take a deadline that was not its own.
    timed_out: bool,
}

/// Clears an environment's in-flight slot when its Gateway read ends or is dropped, so callers
/// waiting on a read whose caller went away start one of their own.
struct FetchSlot<'a> {
    links: &'a PeerLinks,
    environment_id: &'a str,
    read: tokio::sync::watch::Receiver<Option<ReadEnd>>,
}

impl Drop for FetchSlot<'_> {
    fn drop(&mut self) {
        let mut fetching = crate::lock(&self.links.fetching);
        // Only its own slot: a `link` or `unlink` may have cleared it for a newer read.
        if fetching
            .get(self.environment_id)
            .is_some_and(|read| read.same_channel(&self.read))
        {
            fetching.remove(self.environment_id);
        }
    }
}

impl std::fmt::Debug for PeerLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerLinks")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    conn_support::time::now_ms()
}

fn normalize_host(host: &str) -> String {
    host.to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_owned()
}

/// `isLocalLoopbackHost`.
pub fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.octets()[0] == 127)
}

/// `isTailnetHost`: a `.ts.net` name or Tailscale's IPv6 range.
fn is_tailnet_host(host: &str) -> bool {
    let host = normalize_host(host);
    host.ends_with(".ts.net")
        || host.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| {
            let s = ip.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        })
}

/// `isOrbitWireGuardHost`: Orbit's WireGuard network encrypts every packet between peers.
fn is_orbit_wireguard_host(host: &str) -> bool {
    host.starts_with("10.44.") && host.parse::<std::net::Ipv4Addr>().is_ok()
}

/// `peerOrigin`: the base URL a peer is reached at, as its origin. Plain http only where the
/// network already encrypts.
fn peer_origin(url: &str) -> Result<String, PeerLinkError> {
    let unreachable = |message: String| PeerLinkError::new("unreachable", message);
    let parsed = url::Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| unreachable(format!("{url} is not an http or https address.")))?;
    let host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() == "http"
        && !is_loopback_host(host)
        && !is_tailnet_host(host)
        && !is_orbit_wireguard_host(host)
    {
        return Err(unreachable(format!(
            "{url} is plain http, which would send the link's credentials unencrypted. Use its https address, its Tailscale address, or its Orbit WireGuard address."
        )));
    }
    Ok(parsed.origin().ascii_serialization())
}

/// `probeTimeout`: a tailnet or relayed route to a waking machine takes longer than loopback.
fn probe_timeout(origin: &str) -> Duration {
    let loopback = url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    Duration::from_secs(if loopback { 3 } else { 10 })
}

/// The system error under a failed connection, named as Node names it.
fn connection_code(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("refused") {
        Some("ECONNREFUSED")
    } else if lower.contains("lookup") || lower.contains("nodename") || lower.contains("not known")
    {
        Some("ENOTFOUND")
    } else if lower.contains("unreachable") {
        Some("EHOSTUNREACH")
    } else if lower.contains("reset") {
        Some("ECONNRESET")
    } else {
        None
    }
}

/// `linkLimitsHold`: the peer holds a linked agent to its limits and fences its work.
fn link_limits_hold(descriptor: &Value) -> bool {
    descriptor["capabilities"]["mcpModeLimitHeader"] == true
        && descriptor["capabilities"]["linkFence"] == true
}

fn random_b64(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    base64::url_encode(&bytes)
}

/// Sends a peer HTTP request with proxies disabled (`no_proxy()`) so plain HTTP pairing codes
/// and bearer tokens on loopback/Tailscale/WireGuard can never leak to `HTTP_PROXY`/`ALL_PROXY`.
async fn send_peer(request: HttpRequest) -> Result<HttpResponse, HttpError> {
    http_client::send(request.no_proxy()).await
}

/// The body of an MCP answer: JSON, or one server-sent event carrying JSON.
fn response_json(response: &HttpResponse) -> String {
    let text = response.text();
    if response
        .header("content-type")
        .is_some_and(|t| t.contains("text/event-stream"))
    {
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect()
    } else {
        text
    }
}

impl PeerLinks {
    /// Links alone, without Orbit.
    pub fn new(environment: Arc<Environment>, engine: Arc<dyn Engine>) -> Arc<Self> {
        Self::with_orbit(environment, engine, None)
    }

    /// Links, and the environments `orbit` lists for this Node.
    pub fn with_orbit(
        environment: Arc<Environment>,
        engine: Arc<dyn Engine>,
        orbit: Option<OrbitAccess>,
    ) -> Arc<Self> {
        Arc::new(Self {
            file: environment.state_dir.join(FILE),
            secrets_dir: environment.state_dir.join("secrets"),
            environment,
            engine,
            disk: tokio::sync::Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            answering: Mutex::new(HashSet::new()),
            probes: Arc::new(tokio::sync::Semaphore::new(MAX_PROBES)),
            orbit_on: AtomicBool::new(orbit.as_ref().is_some_and(|o| o.configured)),
            orbit,
            fetching: Mutex::new(HashMap::new()),
        })
    }

    /// Whether Orbit serves this server, as last checked.
    fn orbit_active(&self) -> bool {
        self.orbit.is_some() && self.orbit_on.load(Ordering::Relaxed)
    }

    /// The Gateway when Orbit serves this server. A server not yet seen as registered checks
    /// its auth store once more (off the runtime thread): registration lands after start.
    async fn orbit_gateway(&self) -> Option<&crate::orbit_link::Gateway> {
        let orbit = self.orbit.as_ref()?;
        if !self.orbit_on.load(Ordering::Relaxed) {
            let auth = self.environment.auth.clone();
            let registered = tokio::task::spawn_blocking(move || {
                auth.has_session_labeled(crate::thread_push::REGISTRATION_LABEL)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
            if !registered {
                return None;
            }
            self.orbit_on.store(true, Ordering::Relaxed);
        }
        Some(&orbit.gateway)
    }

    fn own_id(&self) -> &str {
        self.environment.environment_id()
    }

    fn own_label(&self) -> String {
        self.environment.label()
    }

    /// Whether the Linked environments beta (Settings → Labs) is on here. Settings decide when
    /// they name it; otherwise it is on where Orbit serves this server.
    pub fn enabled(&self) -> bool {
        match self
            .environment
            .settings
            .raw()
            .get("linkedEnvironmentsEnabled")
        {
            Some(Value::Bool(on)) => *on,
            _ => self.orbit_active(),
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(PathBuf, PathBuf) -> Result<T, PeerLinkError> + Send + 'static,
    ) -> Result<T, PeerLinkError> {
        let (file, secrets) = (self.file.clone(), self.secrets_dir.clone());
        tokio::task::spawn_blocking(move || work(file, secrets))
            .await
            .map_err(storage)?
    }

    async fn read_rows(&self) -> Result<Vec<Row>, PeerLinkError> {
        let _disk = self.disk.lock().await;
        self.blocking(|file, _| read_file(&file)).await
    }

    async fn read_row(&self, environment_id: &str) -> Result<Option<Row>, PeerLinkError> {
        Ok(self
            .read_rows()
            .await?
            .into_iter()
            .find(|r| r.environment_id == environment_id))
    }

    /// Changes the rows under the file lock and saves them.
    async fn change<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Vec<Row>) -> T + Send + 'static,
    ) -> Result<T, PeerLinkError> {
        let _disk = self.disk.lock().await;
        self.blocking(move |file, _| {
            // Another process (`environment link-orbit`) may change the file too: one lock
            // file holds every read-modify-write across processes. Released when dropped.
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(file.with_extension("lock"))
                .map_err(storage)?;
            lock.lock().map_err(storage)?;
            let mut rows = read_file(&file)?;
            let out = change(&mut rows);
            write_file(&file, rows)?;
            Ok(out)
        })
        .await
    }

    /// The environment answering at `origin` (`probe`). Any failure but a rejected
    /// certificate is tried once more after a second, as T3 retries: a dropped request or a
    /// brief 503 must not list a live peer as down. The timeout bounds both tries.
    async fn probe(&self, origin: &str) -> Result<Value, PeerLinkError> {
        // Bounded: a link's addresses, and every link a listing probes, share the permits.
        let _permit = self.probes.clone().acquire_owned().await.map_err(storage)?;
        let timeout = probe_timeout(origin);
        let url = format!("{origin}/.well-known/t3/environment");
        let once = || async {
            match send_peer(HttpRequest::new(Method::GET, url.clone()).timeout(timeout)).await {
                Ok(response) => descriptor_of(&response).ok_or(Probed::NotT3),
                Err(error) => Err(Probed::Http(error)),
            }
        };
        let attempt = async {
            match once().await {
                Err(error) if !error.rejected_certificate() => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    once().await
                }
                first => first,
            }
        };
        let unreachable = |message: String| PeerLinkError::new("unreachable", message);
        match tokio::time::timeout(timeout, attempt).await {
            Ok(Ok(descriptor)) => Ok(descriptor),
            Err(_) | Ok(Err(Probed::Http(HttpError::Timeout { .. }))) => Err(unreachable(format!(
                "{origin} did not answer within {} seconds.",
                timeout.as_secs()
            ))),
            Ok(Err(Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. },
            ))) if message.to_ascii_lowercase().contains("certificate") => {
                Err(unreachable(format!(
                    "{origin} presented a certificate this machine rejected (UNABLE_TO_VERIFY_LEAF_SIGNATURE)."
                )))
            }
            Ok(Err(Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. },
            ))) => Err(unreachable(match connection_code(&message) {
                Some(code) => format!("{origin} did not answer ({code})."),
                None => format!("{origin} did not answer."),
            })),
            Ok(Err(Probed::Http(HttpError::InvalidUrl))) => {
                Err(unreachable(format!("{origin} did not answer.")))
            }
            Ok(Err(Probed::NotT3)) => Err(PeerLinkError::new(
                "not_a_t3_environment",
                format!(
                    "{origin} answered, but not as a Conn environment this version understands."
                ),
            )),
        }
    }

    /// The descriptor `url` answers with, when it answers as `environment_id`.
    async fn answers_as(&self, url: String, environment_id: String) -> Option<(String, Value)> {
        let found = self.probe(&url).await.ok()?;
        (found["environmentId"] == environment_id.as_str()).then_some((url, found))
    }

    /// The first address that answers as `environment_id`; silent ones never delay it.
    async fn race_answers(
        self: &Arc<Self>,
        urls: &[String],
        environment_id: &str,
        limit: Option<Duration>,
    ) -> Option<(String, Value)> {
        let mut set = JoinSet::new();
        for url in urls {
            let (this, url, id) = (self.clone(), url.clone(), environment_id.to_owned());
            set.spawn(async move { this.answers_as(url, id).await });
        }
        let first = async {
            while let Some(done) = set.join_next().await {
                if let Ok(Some(found)) = done {
                    return Some(found);
                }
            }
            None
        };
        let found = match limit {
            Some(limit) => tokio::time::timeout(limit, first).await.ok().flatten(),
            None => first.await,
        };
        set.abort_all();
        found
    }

    /// `answeringAt`: every address checked for credentials, then the first one probed.
    async fn answering_at(
        &self,
        urls: &[String],
    ) -> Result<(String, Value, Vec<String>), PeerLinkError> {
        let mut origins: Vec<String> = Vec::new();
        for url in urls {
            let origin = peer_origin(url)?;
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        let primary = origins.first().cloned().unwrap_or_default();
        let peer = self.probe(&primary).await?;
        Ok((primary, peer, origins))
    }

    /// `answeringAs`: the addresses that answer as the machine the user picked.
    async fn answering_as(
        self: &Arc<Self>,
        urls: &[String],
        environment_id: &str,
        name: &str,
    ) -> Result<(String, Value, Vec<String>), PeerLinkError> {
        let mut set = JoinSet::new();
        for (index, url) in urls.iter().enumerate() {
            let (this, url, id, name) = (
                self.clone(),
                url.clone(),
                environment_id.to_owned(),
                name.to_owned(),
            );
            set.spawn(async move {
                let checked = async {
                    let origin = peer_origin(&url)?;
                    let host = url::Url::parse(&origin)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_owned))
                        .unwrap_or_default();
                    // Loopback is this machine, where anything may answer as the one picked.
                    if is_loopback_host(&host) {
                        return Err(PeerLinkError::new(
                            "unreachable",
                            format!("{origin} is this machine, not {name}."),
                        ));
                    }
                    let descriptor = this.probe(&origin).await?;
                    if descriptor["environmentId"] != id.as_str() {
                        return Err(PeerLinkError::new(
                            "unreachable",
                            format!(
                                "{origin} now answers as {} ({}), not {name}.",
                                descriptor["label"].as_str().unwrap_or_default(),
                                descriptor["environmentId"].as_str().unwrap_or_default()
                            ),
                        ));
                    }
                    Ok((origin, descriptor))
                };
                (index, checked.await)
            });
        }
        let mut results: Vec<Checked> = Vec::new();
        while let Some(done) = set.join_next().await {
            if let Ok(result) = done {
                results.push(result);
            }
        }
        results.sort_by_key(|(index, _)| *index);
        let matching: Vec<&(String, Value)> = results
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok())
            .collect();
        let Some((primary, peer)) = matching.first().map(|(o, d)| (o.clone(), d.clone())) else {
            let reasons: Vec<String> = results
                .iter()
                .filter_map(|(_, r)| r.as_ref().err().map(|e| e.message.clone()))
                .collect();
            return Err(PeerLinkError::new(
                "unreachable",
                format!(
                    "This environment could not reach {name}: {}",
                    reasons.join(" ")
                ),
            ));
        };
        let mut origins: Vec<String> = Vec::new();
        for (origin, _) in matching {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
        Ok((primary, peer, origins))
    }

    /// `signIn`: register, decide with the pairing code, exchange the code for a token.
    async fn sign_in(
        &self,
        origin: &str,
        input: &LinkInput,
        client_name: &str,
    ) -> Result<(String, u64), PeerLinkError> {
        let incompatible = || {
            PeerLinkError::new(
                "incompatible",
                format!(
                    "{origin} answered in a shape this version does not understand. Update both environments."
                ),
            )
        };
        let stopped = || {
            PeerLinkError::new(
                "unreachable",
                format!("{origin} stopped answering while linking."),
            )
        };
        let post_json = |path: &str, body: Value| {
            HttpRequest::new(Method::POST, format!("{origin}{path}"))
                .header("content-type", "application/json")
                .body(body.to_string().into_bytes())
                .timeout(Duration::from_secs(30))
        };
        let registered = send_peer(post_json(
            "/oauth/mcp/register",
            json!({
                "client_name": client_name,
                "redirect_uris": [LINK_REDIRECT_URI],
                "software_id": crate::oauth::MCP_PEER_LINK_SOFTWARE_ID,
            }),
        ))
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&registered.body).map_err(|_| incompatible())?;
        if registered.status == 400
            && let (Some(_), Some(description)) =
                (body["error"].as_str(), body["error_description"].as_str())
        {
            let reason = if description == crate::oauth::PEER_LINKS_OFF_DESCRIPTION {
                "peer_disabled"
            } else {
                "pairing_rejected"
            };
            return Err(PeerLinkError::new(
                reason,
                format!("The peer refused to register this environment: {description}"),
            ));
        }
        let Some(client_id) = body["client_id"]
            .as_str()
            .filter(|_| registered.status == 201)
        else {
            return Err(incompatible());
        };
        let verifier = random_b64(32);
        let challenge = base64::url_encode(&conn_support::hmac::sha256(verifier.as_bytes()));
        let state = random_b64(16);
        let resource = format!("{origin}/mcp");
        let decided = send_peer(post_json(
            "/oauth/mcp/decision",
            json!({
                "authorization": {
                    "response_type": "code",
                    "client_id": client_id,
                    "redirect_uri": LINK_REDIRECT_URI,
                    "code_challenge": challenge,
                    "code_challenge_method": "S256",
                    "state": state,
                    "resource": resource,
                },
                "decision": {"_tag": "pairing-code", "access": input.access, "code": input.pairing_code},
            }),
        ))
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&decided.body).map_err(|_| incompatible())?;
        if decided.status == 400 && body["_tag"] == "AuthMcpApprovalError" {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                body["message"].as_str().unwrap_or_default(),
            ));
        }
        let Some(redirect) = body["redirectTo"]
            .as_str()
            .filter(|_| decided.status == 200)
        else {
            return Err(incompatible());
        };
        let Ok(redirect) = url::Url::parse(redirect) else {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{origin} answered the sign-in with an address this version cannot read. Update both environments."
                ),
            ));
        };
        let param = |name: &str| {
            redirect
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        let (Some(code), true) = (param("code"), param("state").as_deref() == Some(&state)) else {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                param("error_description").unwrap_or_else(|| {
                    "The peer did not approve the link. Check the pairing code and try again."
                        .to_owned()
                }),
            ));
        };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", &code)
            .append_pair("redirect_uri", LINK_REDIRECT_URI)
            .append_pair("client_id", client_id)
            .append_pair("code_verifier", &verifier)
            .append_pair("resource", &resource)
            .finish();
        let token = send_peer(
            HttpRequest::new(Method::POST, format!("{origin}/oauth/mcp/token"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.into_bytes())
                .timeout(Duration::from_secs(30)),
        )
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&token.body).map_err(|_| incompatible())?;
        if token.status == 400
            && let Some(description) = body["error_description"].as_str()
        {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                format!("The peer refused the sign-in: {description}"),
            ));
        }
        match (
            body["access_token"].as_str(),
            body["expires_in"].as_f64(),
            token.status,
        ) {
            (Some(access_token), Some(expires_in), 200) if expires_in >= 0.0 => {
                Ok((access_token.to_owned(), expires_in as u64))
            }
            _ => Err(incompatible()),
        }
    }

    /// `PeerLinks.link`.
    pub async fn link(self: &Arc<Self>, input: LinkInput) -> Result<Value, PeerLinkError> {
        if !self.enabled() {
            return Err(PeerLinkError::new("disabled", conn_mcp::LINKS_OFF_HERE));
        }
        if !crate::auth::is_mcp_access(&input.access) {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                "Unknown access level.",
            ));
        }
        let urls = link_addresses(&input);
        let (primary, peer, origins) = match &input.expected_environment_id {
            None => self.answering_at(&urls).await?,
            Some(expected) => {
                let name = input
                    .expected_label
                    .clone()
                    .unwrap_or_else(|| expected.clone());
                self.answering_as(&urls, expected, &name).await?
            }
        };
        let peer_id = peer["environmentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let peer_label = peer["label"].as_str().unwrap_or_default().to_owned();
        // An address alone renews a link only where the link already reaches it.
        if input.expected_environment_id.is_none()
            && let Some(existing) = self.read_row(&peer_id).await?
            && !existing.expired(now_ms())
            && !existing.urls.contains(&primary)
        {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                format!(
                    "{primary} answers as {}, which is already linked at another address. If {} moved, forget that link first.",
                    existing.label, existing.label
                ),
            ));
        }
        if peer_id == self.own_id() {
            return Err(PeerLinkError::new(
                "self",
                "That address is this environment.",
            ));
        }
        if !link_limits_hold(&peer) {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{peer_label} runs a Conn version that cannot keep a linked agent's limits. Update it, then link again."
                ),
            ));
        }
        let (token, expires_in) = self
            .sign_in(&primary, &input, &format!("Conn · {}", self.own_label()))
            .await?;
        let now = now_ms();
        let row = Row {
            environment_id: peer_id.clone(),
            secret_name: format!("peer-link-{}", conn_support::hex::random_hex(16)),
            label: peer_label,
            urls: origins,
            access: input.access.clone(),
            linked_at_ms: now,
            expires_at_ms: now.saturating_add(expires_in.saturating_mul(1000)),
            last_reached_at_ms: Some(now),
            last_error: None,
        };
        let link = row.to_link();
        // The token goes under a name of its own before the row points at it.
        let (secret, value) = (row.secret_name.clone(), token);
        self.blocking(move |_, dir| {
            conn_support::secret_store::write(&dir, &secret, value.as_bytes()).map_err(storage)
        })
        .await?;
        let new_secret = row.secret_name.clone();
        let saved = self
            .change(move |rows| {
                let previous = rows
                    .iter()
                    .position(|r| r.environment_id == row.environment_id)
                    .map(|i| rows.remove(i));
                // Full: nothing changes, and the caller removes the new token.
                if previous.is_none() && rows.len() >= MAX_LINKS {
                    return None;
                }
                rows.push(row);
                Some(previous)
            })
            .await;
        let previous = match saved {
            Ok(Some(previous)) => previous,
            Ok(None) | Err(_) => {
                let secret = new_secret.clone();
                let _ = self
                    .blocking(move |_, dir| {
                        conn_support::secret_store::remove(&dir, &secret).map_err(storage)
                    })
                    .await;
                return Err(match saved {
                    Err(error) => error,
                    _ => PeerLinkError::new(
                        "storage",
                        format!(
                            "This environment keeps at most {MAX_LINKS} links. Forget one first."
                        ),
                    ),
                });
            }
        };
        if let Some(previous) = previous.filter(|p| p.secret_name != new_secret) {
            let _ = self
                .blocking(move |_, dir| {
                    conn_support::secret_store::remove(&dir, &previous.secret_name).map_err(storage)
                })
                .await;
        }
        // A record only: calls still go through Orbit. Sessions opened before are dropped.
        self.forget_orbit(&peer_id);
        Ok(link)
    }

    /// A peer's label follows its machine name.
    async fn with_label(&self, row: &mut Row, label: &str) {
        if row.label == label {
            return;
        }
        row.label = label.to_owned();
        let (id, label) = (row.environment_id.clone(), label.to_owned());
        let _ = self
            .change(move |rows| {
                if let Some(r) = rows.iter_mut().find(|r| r.environment_id == id) {
                    r.label = label;
                }
            })
            .await;
    }

    /// `PeerLinks.list`: every stored link with whether it answers now. The `peerLinks.list`
    /// method shows these: a user manages stored links there. A record only: the probe sends
    /// no credential, and calls never use a stored link.
    pub async fn list_links(self: &Arc<Self>) -> Result<Vec<Value>, PeerLinkError> {
        let rows = self.read_rows().await?;
        self.list_entries(rows.into_iter().map(Listed::Link).collect())
            .await
    }

    /// The environments Orbit lists for this Node, each once, with whether it answers now.
    /// `conn_environment_links` shows these. A stored link is not listed: calls never use it.
    /// Without an answer from Orbit, nothing is listed. A listing is not access: every call
    /// still asks Orbit for its session.
    pub async fn list(self: &Arc<Self>) -> Result<Vec<Value>, PeerLinkError> {
        let orbit = self.orbit_environments().await;
        self.list_entries(orbit.into_iter().map(Listed::Orbit).collect())
            .await
    }

    /// The environments Orbit lists for this Node, without this one; none when Orbit does not
    /// serve this server or does not answer in time.
    async fn orbit_environments(&self) -> Vec<OrbitEnvironment> {
        let Some(gateway) = self.orbit_gateway().await else {
            return Vec::new();
        };
        match tokio::time::timeout(ORBIT_LIST_TIMEOUT, gateway.environments()).await {
            Ok(Ok(environments)) => environments
                .into_iter()
                .filter(|e| e.environment_id != self.own_id())
                .take(MAX_LINKS)
                .collect(),
            Ok(Err(error)) => {
                // A fixed category: the Gateway's own code is text from outside.
                let why = match error.code.as_str() {
                    "gateway.unreachable" => "the Gateway did not answer",
                    "gateway.response_invalid" => "the Gateway's answer could not be read",
                    _ => "the Gateway refused",
                };
                eprintln!("conn-server: Orbit environments not listed: {why}");
                Vec::new()
            }
            Err(_) => {
                eprintln!(
                    "conn-server: Orbit environments not listed: the Gateway did not answer within {} seconds",
                    ORBIT_LIST_TIMEOUT.as_secs()
                );
                Vec::new()
            }
        }
    }

    async fn list_entries(
        self: &Arc<Self>,
        mut entries: Vec<Listed>,
    ) -> Result<Vec<Value>, PeerLinkError> {
        entries.sort_by(|a, b| a.order().cmp(&b.order()));
        let now = now_ms();
        let mut set = JoinSet::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let this = self.clone();
            set.spawn(async move {
                let link = match entry {
                    Listed::Link(row) => this.listed_link(row, now).await,
                    Listed::Orbit(environment) => this.listed_orbit(environment, now).await,
                };
                (index, link)
            });
        }
        let mut out = Vec::new();
        while let Some(done) = set.join_next().await {
            if let Ok(entry) = done {
                out.push(entry);
            }
        }
        out.sort_by_key(|(index, _)| *index);
        Ok(out.into_iter().map(|(_, link)| link).collect())
    }

    /// A stored link, probed without its credential.
    async fn listed_link(self: &Arc<Self>, mut row: Row, now: u64) -> Value {
        let status = if row.expired(now) {
            "expired"
        } else {
            match self
                .race_answers(&row.urls, &row.environment_id, Some(LIST_PROBE_TIMEOUT))
                .await
            {
                Some((_, peer)) => {
                    let label = peer["label"].as_str().unwrap_or_default().to_owned();
                    self.with_label(&mut row, &label).await;
                    "reachable"
                }
                None => "unreachable",
            }
        };
        let mut link = row.to_link();
        link["status"] = json!(status);
        link
    }

    /// An environment Orbit lists, probed at Orbit's address. Calls there use Orbit's held
    /// session, at full access, while Orbit grants it.
    async fn listed_orbit(self: &Arc<Self>, environment: OrbitEnvironment, now: u64) -> Value {
        let id = environment.environment_id.clone();
        let urls: Vec<String> = peer_origin(&environment.url).into_iter().collect();
        let found = self
            .race_answers(&urls, &id, Some(LIST_PROBE_TIMEOUT))
            .await;
        let label = found
            .as_ref()
            .and_then(|(_, peer)| peer["label"].as_str())
            .filter(|l| !l.trim().is_empty())
            .map_or_else(|| environment.label.clone(), str::to_owned);
        let lapsed = environment.status == "session_expired";
        let status = match &found {
            Some(_) => "reachable",
            None if lapsed => "expired",
            None => "unreachable",
        };
        let last_error = match &found {
            Some(_) => None,
            None if environment.power_state.as_deref() == Some("stopped") => Some(format!(
                "The Orbit Instance that serves {label} is asleep. Wake it to reach it."
            )),
            None if lapsed => Some(format!(
                "Orbit's admin session on {label} expired. That server renews it when it registers with Orbit again."
            )),
            None => None,
        };
        json!({
            "environmentId": id,
            "label": label,
            "urls": urls,
            "access": "full-access",
            "expiresAt": environment
                .admin_session_expires_at
                .clone()
                .unwrap_or_else(|| iso_from_ms(now)),
            "lastError": last_error,
            "status": status,
        })
    }

    /// `PeerLinks.unlink`: forgets the link here. The peer lists its session until revoked there.
    pub async fn unlink(&self, environment_id: &str) -> Result<bool, PeerLinkError> {
        let id = environment_id.to_owned();
        let removed = self
            .change(move |rows| {
                let before = rows.len();
                let mut gone = Vec::new();
                rows.retain(|r| {
                    let keep = r.environment_id != id;
                    if !keep {
                        gone.push(r.secret_name.clone());
                    }
                    keep
                });
                (before != rows.len(), gone)
            })
            .await?;
        let (removed, secrets) = removed;
        for secret in secrets {
            self.blocking(move |_, dir| {
                conn_support::secret_store::remove(&dir, &secret).map_err(storage)
            })
            .await?;
        }
        self.forget_orbit(environment_id);
        Ok(removed)
    }

    /// After a `link` or `unlink`: drops the MCP sessions open to `environment_id`, and frees
    /// its in-flight Gateway read slot, so the next call reads Orbit afresh.
    fn forget_orbit(&self, environment_id: &str) {
        crate::lock(&self.fetching).remove(environment_id);
        self.forget_sessions(environment_id);
    }

    /// Drops every MCP session open to `environment_id`.
    fn forget_sessions(&self, environment_id: &str) {
        let prefix = format!("{environment_id} ");
        crate::lock(&self.sessions).retain(|key, _| !key.starts_with(&prefix));
    }

    /// `PeerLinks.resolve`: Orbit's authority for one call to `environment_id`, read now. A
    /// stored link, a session an earlier call used, or a listing never stands in for it.
    async fn resolve(self: &Arc<Self>, environment_id: &str) -> Result<Resolved, PeerLinkError> {
        self.orbit_session(environment_id, None).await
    }

    /// This Node's held session on `environment_id`, from Orbit, within the read's own
    /// deadline ([`held_session::MAX_DEADLINE`]). See [`Self::orbit_session_within`].
    async fn orbit_session(
        self: &Arc<Self>,
        environment_id: &str,
        stale: Option<&Secret>,
    ) -> Result<Resolved, PeerLinkError> {
        self.orbit_session_within(environment_id, stale, None).await
    }

    /// This Node's held session on `environment_id`, read from Orbit now. Callers for one
    /// environment that overlap a Gateway read share it and its result, a failure included.
    /// A caller after the read ended reads again: no result outlives its read. `stale` is a
    /// token the environment refused: Orbit handing it out again refuses the call.
    ///
    /// One deadline covers the caller's whole wait, reads, waits on another caller's read and
    /// the address check included: `limit`, at most [`held_session::MAX_DEADLINE`]. A waiter
    /// whose read ran out of the reader's shorter time reads again with its own time left. A
    /// caller that goes away cancels its read; its waiters then read on their own.
    async fn orbit_session_within(
        self: &Arc<Self>,
        environment_id: &str,
        stale: Option<&Secret>,
        limit: Option<Duration>,
    ) -> Result<Resolved, PeerLinkError> {
        let held = self
            .orbit_held_within(environment_id, limit)
            .await?
            .resolved();
        if stale.is_some_and(|stale| held.token == *stale) {
            return Err(PeerLinkError::new(
                "node_access",
                format!(
                    "{environment_id} refused this Node's session from Orbit, and Orbit handed out the same session again. Check this Node's node access in Orbit, then try again."
                ),
            ));
        }
        Ok(held)
    }

    async fn orbit_held_within(
        self: &Arc<Self>,
        environment_id: &str,
        limit: Option<Duration>,
    ) -> Result<Held, PeerLinkError> {
        let Some(gateway) = self.orbit_gateway().await else {
            return Err(PeerLinkError::new(
                "unknown_link",
                format!(
                    "This environment reaches {environment_id} only through Orbit, and Orbit does not serve this server. Use an environmentId from conn_environment_links, which lists the Orbit instances and Nodes this machine reaches."
                ),
            ));
        };
        let budget = limit.map_or(held_session::MAX_DEADLINE, |limit| {
            limit.min(held_session::MAX_DEADLINE)
        });
        let deadline = tokio::time::Instant::now() + budget;
        let out_of_time = || {
            crate::orbit_link::session_failure(
                &HeldReadError::Hold(HoldError::TimedOut { operation_id: None }),
                environment_id,
            )
        };
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(out_of_time());
            }
            let waiting = {
                let mut fetching = crate::lock(&self.fetching);
                match fetching.get(environment_id) {
                    Some(read) => Err(read.clone()),
                    None => {
                        let (sender, receiver) = tokio::sync::watch::channel(None);
                        fetching.insert(environment_id.to_owned(), receiver.clone());
                        Ok((sender, receiver))
                    }
                }
            };
            match waiting {
                Ok((sender, read)) => {
                    // On cancellation, clear the slot before dropping `sender` wakes waiters.
                    // On completion too: a caller that comes after this read reads again.
                    let _slot = FetchSlot {
                        links: self,
                        environment_id,
                        read,
                    };
                    let end = self.fetch_held(gateway, environment_id, deadline).await;
                    drop(_slot);
                    let fetched = end.fetched.clone();
                    sender.send_replace(Some(end));
                    return fetched;
                }
                Err(mut read) => {
                    let end =
                        match tokio::time::timeout_at(deadline, read.wait_for(Option::is_some))
                            .await
                        {
                            Err(_) => return Err(out_of_time()),
                            Ok(Ok(end)) => end.clone(),
                            // The caller reading it went away: read again.
                            Ok(Err(_)) => continue,
                        };
                    let Some(end) = end else {
                        return Err(PeerLinkError::new("orbit", "Orbit's answer was lost."));
                    };
                    // The reader's time ran out before ours: read again with ours.
                    if end.timed_out && tokio::time::Instant::now() < deadline {
                        continue;
                    }
                    let held = end.fetched?;
                    // A waiter may wake late: a session that ended meanwhile is not used.
                    if held.expires_at_ms <= now_ms() {
                        return Err(ended_before_use(environment_id));
                    }
                    return Ok(held);
                }
            }
        }
    }

    /// One Gateway read of the held session on `environment_id`, checked against the address's
    /// descriptor, all by `deadline`. Nothing is kept.
    async fn fetch_held(
        &self,
        gateway: &crate::orbit_link::Gateway,
        environment_id: &str,
        deadline: tokio::time::Instant,
    ) -> ReadEnd {
        let failed = |error: HeldReadError| ReadEnd {
            timed_out: error.timed_out(),
            fetched: Err(crate::orbit_link::session_failure(&error, environment_id)),
        };
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let session = match gateway.held_session(environment_id, Some(left)).await {
            Ok(session) => session,
            Err(error) => return failed(error),
        };
        let token = session.token.clone();
        // The address check counts against the same deadline.
        let checked =
            match tokio::time::timeout_at(deadline, self.check_held(environment_id, session)).await
            {
                Ok(checked) => checked,
                Err(_) => {
                    return failed(HeldReadError::Hold(HoldError::TimedOut {
                        operation_id: None,
                    }));
                }
            };
        // What the address says may echo the bearer: it is struck out of every error.
        ReadEnd {
            fetched: checked.map_err(|error| PeerLinkError {
                message: redact(&error.message, &token),
                ..error
            }),
            timed_out: false,
        }
    }

    /// `session` once its address answers as `environment_id`, keeps a caller's limits, and the
    /// session has not ended meanwhile.
    async fn check_held(
        &self,
        environment_id: &str,
        session: crate::orbit_link::HeldSession,
    ) -> Fetched {
        // The bearer goes only to an address that answers as that environment.
        let origin = peer_origin(&session.url)?;
        let descriptor = self.probe(&origin).await?;
        if descriptor["environmentId"] != environment_id {
            return Err(PeerLinkError::new(
                "unreachable",
                format!(
                    "Orbit's address for {environment_id}, {origin}, answers as {} ({}).",
                    descriptor["label"].as_str().unwrap_or_default(),
                    descriptor["environmentId"].as_str().unwrap_or_default()
                ),
            ));
        }
        let label = descriptor["label"].as_str().unwrap_or_default();
        if !link_limits_hold(&descriptor) {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{label} runs a Conn version that cannot keep a calling agent's limits. Update it, then try again."
                ),
            ));
        }
        // A session that ended while the address was checked is not sent.
        if session.expires_at_ms <= now_ms() {
            return Err(ended_before_use(environment_id));
        }
        Ok(Held {
            url: origin,
            token: session.token,
            expires_at_ms: session.expires_at_ms,
        })
    }

    fn mcp_request(
        url: &str,
        token: &Secret,
        body: &Value,
        headers: &[(&'static str, String)],
    ) -> HttpRequest {
        let mut request = HttpRequest::new(Method::POST, format!("{url}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .secret_header("authorization", "Bearer ", token.clone())
            .body(body.to_string().into_bytes());
        for (name, value) in headers {
            request = request.header(name, value.clone());
        }
        request
    }

    async fn open_session(
        &self,
        url: &str,
        token: &Secret,
        limit: &(&'static str, String),
    ) -> Result<String, Attempt> {
        let timeout = probe_timeout(url);
        let open = async {
            let initialized = send_peer(
                Self::mcp_request(
                    url,
                    token,
                    &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                        "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                        "clientInfo": {"name": "t3code-peer", "version": "1"},
                    }}),
                    std::slice::from_ref(limit),
                )
                .timeout(timeout),
            )
            .await
            .map_err(|_| Attempt::failed("orchestration_error", STOPPED_ANSWERING))?;
            if initialized.status == 403 {
                return Err(Attempt::failed(
                    "orchestration_error",
                    LINKED_ENVIRONMENTS_OFF_THERE,
                ));
            }
            let session = initialized.header("mcp-session-id").map(str::to_owned);
            let Some(session) = session.filter(|_| initialized.status == 200) else {
                return Err(if initialized.status == 401 {
                    Attempt::Unauthorized
                } else {
                    Attempt::failed(
                        "orchestration_error",
                        format!(
                            "The linked environment refused to start an MCP session (HTTP {}).",
                            initialized.status
                        ),
                    )
                });
            };
            let _ = send_peer(
                Self::mcp_request(
                    url,
                    token,
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    &[
                        limit.clone(),
                        ("mcp-session-id", session.clone()),
                        ("mcp-protocol-version", PROTOCOL_VERSION.to_owned()),
                    ],
                )
                .timeout(timeout),
            )
            .await;
            Ok(session)
        };
        tokio::time::timeout(timeout, open)
            .await
            .unwrap_or_else(|_| Err(Attempt::failed("orchestration_error", STOPPED_ANSWERING)))
    }

    /// `PeerMcpClient.call`: runs a tool on the peer and returns its structured result. Every
    /// call reads Orbit's authority first; a stored link is never written or used.
    pub async fn call(self: &Arc<Self>, call: PeerCall) -> Result<Value, PeerFailure> {
        self.call_once(&call).await.map_err(|e| match e {
            Answered::Refused(f) | Answered::Failed(f) => f,
        })
    }

    async fn call_once(self: &Arc<Self>, call: &PeerCall) -> Result<Value, Answered> {
        // One way in and one fresh session per call, whichever name the tool goes by.
        let mut resolved = self
            .resolve(&call.environment_id)
            .await
            .map_err(unresolved)?;
        let mut refreshed = false;
        let answer = self
            .call_as(call, &call.tool, &mut resolved, &mut refreshed)
            .await;
        // A peer from before the `conn_*` rename knows its tools only by their `t3_*` names.
        if let Err(Answered::Refused(refused)) = &answer
            && let Some(rest) = call.tool.strip_prefix("conn_")
            && refused.message == format!("Tool '{}' not found", call.tool)
        {
            return self
                .call_as(call, &format!("t3_{rest}"), &mut resolved, &mut refreshed)
                .await;
        }
        answer
    }

    /// One `tools/call` of `call` on the peer at `resolved`, under the tool name `tool`. A 401
    /// drops the MCP sessions; Orbit is read once more, once per call (`refreshed`), and a
    /// session other than the refused one gets one more try and replaces `resolved`. A second
    /// 401, or Orbit handing out the refused session again, ends the call.
    async fn call_as(
        self: &Arc<Self>,
        call: &PeerCall,
        tool: &str,
        resolved: &mut Resolved,
        refreshed: &mut bool,
    ) -> Result<Value, Answered> {
        let id = call.environment_id.as_str();
        match self.call_at(call, tool, resolved).await {
            Err(Attempt::Unauthorized) => {}
            other => return settled(resolved, other),
        }
        self.forget_sessions(id);
        if *refreshed {
            return Err(refused_too(id));
        }
        *refreshed = true;
        *resolved = self
            .orbit_session(id, Some(&resolved.token))
            .await
            .map_err(unresolved)?;
        match self.call_at(call, tool, resolved).await {
            Err(Attempt::Unauthorized) => {
                self.forget_sessions(id);
                Err(refused_too(id))
            }
            other => settled(resolved, other),
        }
    }

    /// One `tools/call` of `call` at `resolved`. A token that has ended is never sent: it
    /// counts as refused, so a fresh one may follow.
    async fn call_at(
        self: &Arc<Self>,
        call: &PeerCall,
        tool: &str,
        resolved: &Resolved,
    ) -> Result<Value, Attempt> {
        if !resolved.live() {
            return Err(Attempt::Unauthorized);
        }
        let limit = (
            "t3-mode-limit",
            format!(
                "{}/{}",
                call.limits.runtime_mode, call.limits.interaction_mode
            ),
        );
        let mut headers = vec![limit.clone()];
        if let Some(sender) = &call.sender {
            let title: String = sender.title.chars().take(SENDER_TITLE_MAX_CHARS).collect();
            headers.push((
                "t3-sender-thread",
                [
                    sender.environment_id.as_str(),
                    sender.thread_id.as_str(),
                    title.as_str(),
                ]
                .map(enc)
                .join("/"),
            ));
        }
        // A session opened with one bearer is never used with another.
        let key = format!("{} {}", call.environment_id, resolved.url);
        let existing = crate::lock(&self.sessions)
            .get(&key)
            .filter(|(token, _)| *token == resolved.token)
            .map(|(_, session)| session.clone());
        let session = match existing {
            Some(session) => session,
            None => {
                let session = self
                    .open_session(&resolved.url, &resolved.token, &limit)
                    .await?;
                self.remember_session(&key, &resolved.token, &session);
                session
            }
        };
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": Value::Object(call.arguments.clone())}});
        let send = |session: String| {
            let mut headers = headers.clone();
            headers.push(("mcp-session-id", session));
            headers.push(("mcp-protocol-version", PROTOCOL_VERSION.to_owned()));
            send_peer(
                Self::mcp_request(&resolved.url, &resolved.token, &body, &headers)
                    .timeout(CALL_TIMEOUT),
            )
        };
        let stopped = || Attempt::failed("orchestration_error", STOPPED_ANSWERING);
        let mut response = send(session).await.map_err(|_| stopped())?;
        // The peer keeps sessions in memory: after a restart it answers 404.
        if response.status == 404 {
            let renewed = self
                .open_session(&resolved.url, &resolved.token, &limit)
                .await?;
            self.remember_session(&key, &resolved.token, &renewed);
            response = send(renewed).await.map_err(|_| stopped())?;
        }
        match response.status {
            401 => return Err(Attempt::Unauthorized),
            403 => {
                return Err(Attempt::failed(
                    "orchestration_error",
                    LINKED_ENVIRONMENTS_OFF_THERE,
                ));
            }
            200 => {}
            status => {
                return Err(Attempt::failed(
                    "orchestration_error",
                    format!("The linked environment answered HTTP {status}."),
                ));
            }
        }
        let unexpected = || {
            Attempt::failed(
                "orchestration_error",
                "The linked environment answered in an unexpected shape.",
            )
        };
        let reply: Value =
            serde_json::from_str(&response_json(&response)).map_err(|_| unexpected())?;
        if let Some(message) = reply.get("error").and_then(|e| e["message"].as_str()) {
            return Err(Answered::Refused(failure("invalid_request", message)).into());
        }
        let Some(result) = reply.get("result").filter(|r| r.is_object()) else {
            return Err(Attempt::failed(
                "invalid_request",
                "The linked environment returned no result.",
            ));
        };
        let Some(content) = result["content"].as_array() else {
            return Err(unexpected());
        };
        let text: String = content
            .iter()
            .map(|part| part["text"].as_str().unwrap_or_default())
            .collect();
        if result["isError"] == true {
            // A refusal keeps the peer's own code, so the agent sees why it was refused.
            let refused = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                let code = v["code"].as_str()?;
                let message = v["message"].as_str()?;
                (conn_mcp_failure_code(code) == code).then(|| failure(code, message))
            });
            return Err(Answered::Refused(refused.unwrap_or_else(|| {
                failure(
                    "orchestration_error",
                    if text.is_empty() {
                        "The linked environment refused the call.".to_owned()
                    } else {
                        text.clone()
                    },
                )
            }))
            .into());
        }
        // Decoded with the tool's success shape, as `PeerMcpClient` does: `{}` for a launch is
        // not a launch.
        serde_json::from_str::<Value>(&text)
            .ok()
            .filter(|value| conn_mcp::tool_result_matches(&call.tool, value))
            .ok_or_else(|| {
                Attempt::failed(
                    "orchestration_error",
                    "The linked environment's answer did not match this version. Update both environments.",
                )
            })
    }

    fn remember_session(&self, key: &str, token: &Secret, session: &str) {
        let mut sessions = crate::lock(&self.sessions);
        if !sessions.contains_key(key)
            && sessions.len() >= MAX_SESSIONS
            && let Some(old) = sessions.keys().next().cloned()
        {
            sessions.remove(&old);
        }
        sessions.insert(key.to_owned(), (token.clone(), session.to_owned()));
    }

    /// What `/mcp` knows of `environment_id` without asking it: Orbit's listing (full
    /// access). A stored link is not a way in, so it is never shown here. Knowing an
    /// environment is not access: the call still asks Orbit.
    async fn info(&self, environment_id: &str) -> Result<Option<LinkInfo>, PeerLinkError> {
        if environment_id == self.own_id() {
            return Ok(None);
        }
        let Some(gateway) = self.orbit_gateway().await else {
            return Ok(None);
        };
        let Ok(Ok(environments)) =
            tokio::time::timeout(ORBIT_LIST_TIMEOUT, gateway.environments()).await
        else {
            return Ok(None);
        };
        Ok(environments
            .into_iter()
            .find(|e| e.environment_id == environment_id)
            .map(|found| LinkInfo {
                label: found.label,
                access: "full-access".to_owned(),
                expired: false,
            }))
    }

    /// A stored link that has not expired, as a record for a link card.
    async fn usable_link(&self, environment_id: &str) -> Result<Option<Row>, PeerLinkError> {
        Ok(self
            .read_row(environment_id)
            .await?
            .filter(|r| !r.expired(now_ms())))
    }

    /// Where Orbit may serve this server but has not registered it yet, checks for that now
    /// and then, so Linked environments turns on once it has. Stored links get no upkeep:
    /// their tokens are never sent.
    pub fn start_upkeep(self: &Arc<Self>) {
        if self.orbit.is_some() && !self.orbit_active() {
            let links = self.clone();
            tokio::spawn(async move {
                while links.orbit_gateway().await.is_none() {
                    tokio::time::sleep(ORBIT_CHECK_INTERVAL).await;
                }
            });
        }
    }
}

/// The addresses a link tries, every one in the order given (`[url, ...alternateUrls]`);
/// the origins they reach are kept once each.
fn link_addresses(input: &LinkInput) -> Vec<String> {
    std::iter::once(&input.url)
        .chain(input.alternate_urls.iter().flatten())
        .cloned()
        .collect()
}

/// Why one descriptor request did not answer as a T3 environment.
enum Probed {
    Http(HttpError),
    NotT3,
}

impl Probed {
    /// A certificate this machine rejected: trying again would not change it.
    fn rejected_certificate(&self) -> bool {
        matches!(
            self,
            Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. }
            ) if message.to_ascii_lowercase().contains("certificate")
        )
    }
}

/// The `ExecutionEnvironmentDescriptor` a 200 answer carries, when it has every field the
/// contract requires (`packages/contracts/src/environment.ts`).
fn descriptor_of(response: &HttpResponse) -> Option<Value> {
    if response.status != 200 {
        return None;
    }
    let descriptor: Value = serde_json::from_slice(&response.body).ok()?;
    let text = |key: &str| {
        descriptor[key]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let platform = &descriptor["platform"];
    let platform_ok = platform["os"]
        .as_str()
        .is_some_and(|os| matches!(os, "darwin" | "linux" | "windows" | "unknown"))
        && platform["arch"]
            .as_str()
            .is_some_and(|arch| matches!(arch, "arm64" | "x64" | "other"));
    (text("environmentId")
        && text("label")
        && text("serverVersion")
        && platform_ok
        && descriptor["capabilities"].is_object())
    .then_some(descriptor)
}

/// One address checked in `answering_as`, by its place in the list.
type Checked = (usize, Result<(String, Value), PeerLinkError>);

/// A stored link (a record), or an environment Orbit lists.
enum Listed {
    Link(Row),
    Orbit(OrbitEnvironment),
}

impl Listed {
    /// Listings run by name, then id.
    fn order(&self) -> (&str, &str) {
        match self {
            Listed::Link(row) => (&row.label, &row.environment_id),
            Listed::Orbit(environment) => (&environment.label, &environment.environment_id),
        }
    }
}

/// A card being answered; dropped, it frees the card for another answer.
struct Reservation {
    peers: Arc<PeerLinks>,
    item: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        crate::lock(&self.peers.answering).remove(&self.item);
    }
}

/// A forwarded call's end: the peer refused (it answered) or the call failed.
enum Answered {
    Refused(PeerFailure),
    Failed(PeerFailure),
}

/// One try at a peer: its end, or a 401 that a fresh session may get past.
enum Attempt {
    Answered(Answered),
    Unauthorized,
}

impl Attempt {
    fn failed(code: &str, message: impl Into<String>) -> Self {
        Attempt::Answered(Answered::Failed(failure(code, message)))
    }
}

impl From<Answered> for Attempt {
    fn from(answered: Answered) -> Self {
        Attempt::Answered(answered)
    }
}

/// The end of one try, with its bearer struck from anything the peer echoed.
fn settled(resolved: &Resolved, outcome: Result<Value, Attempt>) -> Result<Value, Answered> {
    let token = &resolved.token;
    match outcome {
        Ok(value) => Ok(redact_value(value, token)),
        Err(Attempt::Answered(Answered::Refused(f))) => {
            Err(Answered::Refused(redact_failure(f, token)))
        }
        Err(Attempt::Answered(Answered::Failed(f))) => {
            Err(Answered::Failed(redact_failure(f, token)))
        }
        Err(Attempt::Unauthorized) => Err(Answered::Failed(failure(
            "capability_denied",
            "The linked environment no longer accepts this Node's session from Orbit.",
        ))),
    }
}

/// A second 401 in one call: the environment refused Orbit's fresh session too.
fn refused_too(environment_id: &str) -> Answered {
    Answered::Failed(failure(
        "capability_denied",
        format!(
            "{environment_id} refused a fresh session from Orbit too. Check this Node's node access in Orbit, then try again."
        ),
    ))
}

/// A way in that could not be found, as the agent hears it.
fn unresolved(error: PeerLinkError) -> Answered {
    let code = match error.reason {
        "unknown_link" => "invalid_request",
        "expired" | "incompatible" | "node_access" => "capability_denied",
        _ => "orchestration_error",
    };
    Answered::Failed(failure(code, error.message))
}

/// A session that ended before it could be used: worth another try.
fn ended_before_use(environment_id: &str) -> PeerLinkError {
    PeerLinkError::new(
        "orbit",
        format!("Orbit's session on {environment_id} ended before it was used. Try again."),
    )
}

/// `text` with the bearer `token` struck out: a peer may echo what it was sent.
fn redact(text: &str, token: &Secret) -> String {
    let token = token.expose();
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "<redacted>")
    }
}

fn redact_failure(failure: PeerFailure, token: &Secret) -> PeerFailure {
    PeerFailure {
        message: redact(&failure.message, token),
        ..failure
    }
}

/// `value` with the bearer `token` struck from every string, keys included.
fn redact_value(value: Value, token: &Secret) -> Value {
    match value {
        Value::String(text) => Value::String(redact(&text, token)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| redact_value(v, token)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (redact(&k, token), redact_value(v, token)))
                .collect(),
        ),
        other => other,
    }
}

fn failure(code: &str, message: impl Into<String>) -> PeerFailure {
    PeerFailure {
        code: code.to_owned(),
        message: message.into(),
    }
}

/// The failure code as `/mcp` keeps it; an unknown one becomes `orchestration_error`.
fn conn_mcp_failure_code(code: &str) -> &str {
    const CODES: &[&str] = &[
        "capability_denied",
        "parent_not_active",
        "provider_unavailable",
        "model_unavailable",
        "runtime_mode_escalation_denied",
        "interaction_mode_escalation_denied",
        "task_not_found",
        "task_not_cancellable",
        "thread_not_found",
        "run_not_found",
        "thread_not_sendable",
        "thread_not_interruptible",
        "invalid_request",
        "orchestration_error",
        "thread_credential_required",
        "target_required",
    ];
    CODES.iter().find(|c| **c == code).copied().unwrap_or("")
}

fn read_file(file: &std::path::Path) -> Result<Vec<Row>, PeerLinkError> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice::<LinksFile>(&bytes)
            .map(|f| f.links)
            .map_err(storage),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(storage(error)),
    }
}

/// A T3 peer link as `t3_carry.rs` reads it from `peer_environment_links`. Its token stays
/// where T3 put it, `secret_name` in the shared secret store.
pub(crate) struct T3PeerLink {
    pub environment_id: String,
    pub secret_name: String,
    pub label: String,
    pub urls: Vec<String>,
    pub access: String,
    pub linked_at_ms: u64,
    pub expires_at_ms: u64,
    pub last_reached_at_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// Writes `peer-links.json` in `state_dir` from a T3 server's links, in T3's listing order.
pub(crate) fn write_t3_import(
    state_dir: &std::path::Path,
    links: Vec<T3PeerLink>,
) -> Result<(), String> {
    let rows = links
        .into_iter()
        .take(MAX_LINKS)
        .map(|l| Row {
            environment_id: l.environment_id,
            secret_name: l.secret_name,
            label: l.label,
            urls: l.urls,
            access: l.access,
            linked_at_ms: l.linked_at_ms,
            expires_at_ms: l.expires_at_ms,
            last_reached_at_ms: l.last_reached_at_ms,
            last_error: l.last_error,
        })
        .collect();
    write_file(&state_dir.join(FILE), rows).map_err(|e| e.message)
}

fn write_file(file: &std::path::Path, links: Vec<Row>) -> Result<(), PeerLinkError> {
    let bytes = serde_json::to_vec_pretty(&LinksFile { version: 1, links }).map_err(storage)?;
    conn_support::fs::write_private(file, &bytes).map_err(storage)
}

// ---- Link cards (`PeerLinkRequests.ts`) ----

fn link_target(card: &Value) -> String {
    card["url"]
        .as_str()
        .or(card["environmentId"].as_str())
        .unwrap_or("a machine")
        .to_owned()
}

/// What the answer tells the agent; never the pairing code.
fn outcome_notice(card: &Value, outcome: &Map<String, Value>) -> (String, Value) {
    let target = link_target(card);
    match outcome.get("linkStatus").and_then(Value::as_str) {
        Some("linked") => {
            let label = outcome
                .get("linkedLabel")
                .and_then(Value::as_str)
                .map_or_else(|| target.clone(), str::to_owned);
            (
                format!(
                    "The user linked {label} with {} access. Pass environmentId {} to act there.",
                    outcome
                        .get("linkedAccess")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    outcome
                        .get("linkedEnvironmentId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
                json!({"source": {"kind": "background_task"}, "outcome": "completed", "summary": format!("Linked {label}")}),
            )
        }
        Some("failed") => (
            format!(
                "Linking {target} failed: {}. Use Orbit to manage node grants and sessions.",
                outcome
                    .get("failure")
                    .and_then(Value::as_str)
                    .unwrap_or("the other environment refused")
            ),
            json!({"source": {"kind": "background_task"}, "outcome": "failed", "summary": format!("Could not link {target}")}),
        ),
        _ => (
            format!("The user declined to link {target}."),
            json!({"source": {"kind": "background_task"}, "outcome": "cancelled", "summary": format!("Declined to link {target}")}),
        ),
    }
}

fn linked_outcome(link: &Row) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("linkStatus".into(), json!("linked"));
    out.insert("linkedEnvironmentId".into(), json!(link.environment_id));
    out.insert("linkedLabel".into(), json!(link.label));
    out.insert("linkedAccess".into(), json!(link.access));
    out
}

fn failed_outcome(message: &str) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("linkStatus".into(), json!("failed"));
    out.insert("failure".into(), json!(message));
    out
}

/// `PeerLinkRequestError`.
pub fn request_error(reason: &str) -> Value {
    json!({"_tag": "PeerLinkRequestError", "reason": reason})
}

impl PeerLinks {
    async fn read_card(&self, thread_id: &str, item_id: &str) -> Result<Option<Value>, String> {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread_id))
            .await
            .map_err(|e| format!("{e:?}"))?;
        if !projection["thread"]["deletedAt"].is_null() {
            return Ok(None);
        }
        Ok(projection["turnItems"].as_array().and_then(|items| {
            items
                .iter()
                .find(|i| i["id"] == item_id && i["type"] == "link_request")
                .cloned()
        }))
    }

    /// Records a card with `outcome`; only the answer that closes it carries `wake`.
    async fn record_card(
        &self,
        card: &Value,
        outcome: &Map<String, Value>,
        command_id: String,
        wake: bool,
    ) -> Result<(), String> {
        let mut command = json!({
            "commandId": command_id,
            "threadId": card["threadId"],
            "runId": card["runId"],
            "nodeId": card["nodeId"],
            "turnItemId": card["id"],
            "reason": card["reason"].as_str().unwrap_or_default(),
        });
        for key in ["url", "environmentId", "hint", "requestedAccess"] {
            if let Some(value) = card.get(key).filter(|v| !v.is_null()) {
                command[key] = value.clone();
            }
        }
        for (key, value) in outcome {
            command[key] = value.clone();
        }
        let own = card["id"].as_str().unwrap_or_default();
        let answering: Vec<String> = crate::lock(&self.answering)
            .iter()
            .filter(|id| id.as_str() != own)
            .cloned()
            .collect();
        command["answeringTurnItemIds"] = json!(answering);
        if wake {
            let (text, notification) = outcome_notice(card, outcome);
            command["wake"] = json!({
                "messageId": format!("message:link-request:{}", card["id"].as_str().unwrap_or_default()),
                "text": text,
                "notification": notification,
            });
        }
        self.engine.record_link_request(command).await
    }

    /// `PeerLinkRequests.answer`: links the machine the user picked and tells the agent.
    pub async fn answer(self: &Arc<Self>, input: Value) -> Result<(), Value> {
        let thread = input["threadId"].as_str().unwrap_or_default().to_owned();
        let item = input["turnItemId"].as_str().unwrap_or_default().to_owned();
        {
            let mut answering = crate::lock(&self.answering);
            if answering.contains(&item) || answering.len() >= MAX_ANSWERING {
                // A second answer racing on one card must not link twice.
                return Err(request_error("already_answered"));
            }
            answering.insert(item.clone());
        }
        let reservation = Reservation {
            peers: self.clone(),
            item: item.clone(),
        };
        // Its own task: once linking may spend the pairing code, the answer finishes and its
        // outcome is recorded even when the client that sent it goes away.
        let this = self.clone();
        let answer = input["answer"].clone();
        tokio::spawn(async move {
            let _reservation = reservation;
            this.answer_card(&thread, &item, &answer).await
        })
        .await
        .unwrap_or_else(|_| Err(request_error("record_failed")))
    }

    async fn answer_card(
        self: &Arc<Self>,
        thread: &str,
        item: &str,
        answer: &Value,
    ) -> Result<(), Value> {
        let card = self
            .read_card(thread, item)
            .await
            .map_err(|_| request_error("load_failed"))?;
        let Some(card) = card.filter(|c| c["runId"].is_string() && c["nodeId"].is_string()) else {
            return Err(request_error("not_found"));
        };
        if card["linkStatus"] != "pending" {
            return Err(request_error("already_answered"));
        }
        let outcome = if card["url"].is_string()
            && card["environmentId"].is_string()
            && answer["type"] == "link"
            && answer["environmentId"].is_string()
        {
            failed_outcome("This request is from before an update. Ask for the link again.")
        } else {
            match answer["type"].as_str() {
                Some("use-existing") => {
                    let id = answer["environmentId"].as_str().unwrap_or_default();
                    match self.usable_link(id).await {
                        Ok(Some(link)) => linked_outcome(&link),
                        Ok(None) => failed_outcome(
                            "That environment is no longer linked here, or its link expired. Link it again.",
                        ),
                        Err(error) => failed_outcome(&error.message),
                    }
                }
                Some("link") => {
                    let urls: Vec<String> = answer["urls"]
                        .as_array()
                        .map(|u| {
                            u.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let input = LinkInput {
                        url: urls.first().cloned().unwrap_or_default(),
                        alternate_urls: urls
                            .get(1..)
                            .filter(|rest| !rest.is_empty())
                            .map(<[String]>::to_vec),
                        pairing_code: answer["pairingCode"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        access: answer["access"].as_str().unwrap_or_default().to_owned(),
                        expected_environment_id: answer["environmentId"]
                            .as_str()
                            .map(str::to_owned),
                        expected_label: answer["label"].as_str().map(str::to_owned),
                    };
                    match self.link(input).await {
                        Ok(link) => {
                            let mut out = Map::new();
                            out.insert("linkStatus".into(), json!("linked"));
                            out.insert("linkedEnvironmentId".into(), link["environmentId"].clone());
                            out.insert("linkedLabel".into(), link["label"].clone());
                            out.insert("linkedAccess".into(), link["access"].clone());
                            out
                        }
                        Err(error) => failed_outcome(&error.message),
                    }
                }
                _ => {
                    let mut out = Map::new();
                    out.insert("linkStatus".into(), json!("declined"));
                    out
                }
            }
        };
        let status = outcome
            .get("linkStatus")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.record_card(
            &card,
            &outcome,
            format!("link-request:{item}:{status}"),
            true,
        )
        .await
        .map_err(|_| request_error("record_failed"))
    }
}

/// `/mcp`'s view of the links.
#[derive(Debug)]
pub struct McpPeers(pub Arc<PeerLinks>);

impl Peers for McpPeers {
    fn enabled(&self) -> bool {
        self.0.enabled()
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { self.0.list().await.map_err(|e| e.message) })
    }

    fn get(&self, environment_id: &str) -> BoxFuture<'_, Result<Option<LinkInfo>, String>> {
        let id = environment_id.to_owned();
        Box::pin(async move { self.0.info(&id).await.map_err(|e| e.message) })
    }

    fn unlink(&self, environment_id: &str) -> BoxFuture<'_, Result<bool, String>> {
        let id = environment_id.to_owned();
        Box::pin(async move { self.0.unlink(&id).await.map_err(|e| e.message) })
    }

    fn call(&self, call: PeerCall) -> BoxFuture<'_, Result<Value, PeerFailure>> {
        Box::pin(async move { self.0.call(call).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Peer links on a fresh state folder with links on, and an engine whose thread has an
    /// active run (the fake provider's `hang`). Returns the links and that thread's id.
    async fn links_with_a_running_thread(name: &str) -> (Arc<PeerLinks>, String) {
        let dir =
            std::env::temp_dir().join(format!("conn-peers-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        let environment = Arc::new(
            Environment::load(&dir, Some("Here".into()), dir.clone(), Default::default()).unwrap(),
        );
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: "/tmp/conn-peers-p".into(),
        }];
        let fake: Arc<dyn conn_provider::Provider> =
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
        config.provider_set = Some(conn_provider::ProviderSet::from(vec![fake]));
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let launched = engine
            .launch_thread(json!({
                "commandId": "launch", "threadId": "thread:card",
                "projectId": conn_engine::SqliteEngine::project_id_for("/tmp/conn-peers-p"),
                "title": "Agent", "runtimeMode": "full-access", "interactionMode": "default",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"messageId": "m", "text": "hang", "attachments": []},
            }))
            .await
            .unwrap();
        let thread = launched["projection"]["thread"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        (PeerLinks::new(environment, engine), thread)
    }

    /// A loopback port that accepts connections and never answers; counts those open at once.
    async fn silent_peer(
        open: Arc<std::sync::atomic::AtomicUsize>,
        most: Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        use std::sync::atomic::Ordering;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let now = open.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                let open = open.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 1024];
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        format!("http://{addr}")
    }

    /// A good `ExecutionEnvironmentDescriptor` for `environmentId` `environment:peer`.
    fn good_descriptor() -> Value {
        json!({
            "environmentId": "environment:peer", "label": "Peer",
            "platform": {"os": "linux", "arch": "x64"}, "serverVersion": "0.0.46",
            "capabilities": {"mcpModeLimitHeader": true, "linkFence": true},
        })
    }

    /// A loopback peer: `GET /.well-known/t3/environment` answers the next of `descriptors`
    /// (the last one repeats) and counts the requests; `POST /mcp` opens a session and answers
    /// `tools/call` with `tool_text` as its one text part.
    async fn fake_peer(
        descriptors: Vec<(u16, String)>,
        tool_text: &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        fake_peer_with(
            descriptors,
            Arc::new(move |_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "content": [{"type": "text", "text": tool_text}],
                }})
            }),
        )
        .await
    }

    /// `fake_peer`, with `reply` building the whole `tools/call` answer from the tool name.
    /// `GET /health` answers `reply("health")`, with the HTTP status in its `_status` field
    /// (default 200). `POST /api/auth/clients/extend` calls
    /// `reply("extend")`; it answers 401 without `Authorization: Bearer token` and the body
    /// `{"sessionTtl":"until-revoked"}`, then that reply, or 500 for `null`.
    async fn fake_peer_with(
        descriptors: Vec<(u16, String)>,
        reply: Arc<dyn Fn(&str) -> Value + Send + Sync>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        fake_peer_auth(descriptors, reply, Arc::new(|_| true)).await
    }

    /// `fake_peer_with`, where `POST /mcp` answers 401 unless `accepts` takes its bearer.
    async fn fake_peer_auth(
        descriptors: Vec<(u16, String)>,
        reply: Arc<dyn Fn(&str) -> Value + Send + Sync>,
        accepts: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = probes.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (counted, descriptors, reply, accepts) = (
                    counted.clone(),
                    descriptors.clone(),
                    reply.clone(),
                    accepts.clone(),
                );
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buf = [0u8; 4096];
                    let (head, body) = loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break (head.to_owned(), body.to_owned());
                            }
                        }
                    };
                    let (status, content_type, extra, reply) = if head.starts_with("GET /health ") {
                        let health = reply("health");
                        let status = health["_status"].as_u64().map_or(200, |s| s as u16);
                        (status, "application/json", "", health.to_string())
                    } else if head.starts_with("GET ") {
                        let n = counted.fetch_add(1, Ordering::SeqCst);
                        let (status, body) = descriptors[n.min(descriptors.len() - 1)].clone();
                        (status, "application/json", "", body)
                    } else if head.starts_with("POST /api/auth/clients/extend ") {
                        let answer = reply("extend");
                        let bearer = head.lines().any(|l| {
                            l.split_once(':').is_some_and(|(name, value)| {
                                name.eq_ignore_ascii_case("authorization")
                                    && value.trim() == "Bearer token"
                            })
                        });
                        let asked = serde_json::from_str::<Value>(&body).ok()
                            == Some(json!({"sessionTtl": "until-revoked"}));
                        match answer {
                            _ if !(bearer && asked) => (401, "application/json", "", String::new()),
                            Value::Null => (500, "application/json", "", String::new()),
                            answer => (200, "application/json", "", answer.to_string()),
                        }
                    } else if !accepts(
                        head.lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case("authorization")
                                    .then(|| value.trim().trim_start_matches("Bearer ").to_owned())
                            })
                            .unwrap_or_default()
                            .as_str(),
                    ) {
                        (401, "application/json", "", String::new())
                    } else {
                        let request: Value = serde_json::from_str(&body).unwrap_or_default();
                        match request["method"].as_str() {
                            Some("initialize") => (
                                200,
                                "application/json",
                                "mcp-session-id: s1\r\n",
                                json!({"jsonrpc": "2.0", "id": 0, "result": {}}).to_string(),
                            ),
                            Some("tools/call") => (
                                200,
                                "application/json",
                                "",
                                reply(request["params"]["name"].as_str().unwrap_or_default())
                                    .to_string(),
                            ),
                            _ => (202, "application/json", "", String::new()),
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), probes)
    }

    /// One 503 from a live peer is retried, as T3 retries any failure but a rejected
    /// certificate (`PeerLinks.test.ts`: "one dropped descriptor request does not list a live
    /// peer as unreachable").
    #[tokio::test(flavor = "current_thread")]
    async fn one_dropped_descriptor_request_is_retried() {
        let (peers, _) = links_with_a_running_thread("retry").await;
        let (url, probes) = fake_peer(
            vec![(503, String::new()), (200, good_descriptor().to_string())],
            "{}",
        )
        .await;
        let found = peers.probe(&url).await.unwrap();
        assert_eq!(found["environmentId"], "environment:peer");
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A descriptor without a required field is not a T3 environment, before any sign-in
    /// (`ExecutionEnvironmentDescriptor`: `platform` and `serverVersion` are required).
    #[tokio::test(flavor = "current_thread")]
    async fn a_descriptor_missing_required_fields_is_refused() {
        let (peers, _) = links_with_a_running_thread("descriptor").await;
        for missing in ["platform", "serverVersion"] {
            let mut descriptor = good_descriptor();
            descriptor.as_object_mut().unwrap().remove(missing);
            let (url, _) = fake_peer(vec![(200, descriptor.to_string())], "{}").await;
            let refused = peers.probe(&url).await.unwrap_err();
            assert_eq!(refused.reason, "not_a_t3_environment", "without {missing}");
        }
        let mut descriptor = good_descriptor();
        descriptor["platform"]["os"] = json!("plan9");
        let (url, _) = fake_peer(vec![(200, descriptor.to_string())], "{}").await;
        assert_eq!(
            peers.probe(&url).await.unwrap_err().reason,
            "not_a_t3_environment"
        );
    }

    /// A peer from before the `conn_*` rename answers "not found" for a `conn_*` name; the
    /// call is sent once more under its `t3_*` name. A tool unknown under both names stays
    /// refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_peer_before_the_rename_gets_the_t3_name() {
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(move |name| {
                seen.lock().unwrap().push(name.to_owned());
                if name == "t3_thread_read" {
                    // The old peer runs the tool: its own refusal comes back.
                    json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                        "content": [{"type": "text", "text": json!({"code": "invalid_request",
                            "message": "Thread 'thread_x' was not found."}).to_string()}]}})
                } else {
                    json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                        "message": format!("Tool '{name}' not found")}})
                }
            }),
        )
        .await;
        let peers = links_with_orbit("legacy", None, Some(held_at(&url)));
        let call = |tool: &str| PeerCall {
            environment_id: "environment:peer".into(),
            tool: tool.into(),
            arguments: Map::new(),
            limits: conn_mcp::PeerLimits {
                runtime_mode: "full-access".into(),
                interaction_mode: "default".into(),
            },
            sender: None,
        };
        let read = peers.call(call("conn_thread_read")).await.unwrap_err();
        assert_eq!(read.message, "Thread 'thread_x' was not found.");
        let refused = peers.call(call("conn_thread_send")).await.unwrap_err();
        assert_eq!(refused.message, "Tool 't3_thread_send' not found");
        assert_eq!(
            *asked.lock().unwrap(),
            [
                "conn_thread_read",
                "t3_thread_read",
                "conn_thread_send",
                "t3_thread_send"
            ]
        );
    }

    /// A forwarded result is decoded with the tool's success shape (`PeerMcpClient`): a peer
    /// answering `{}` to `conn_thread_launch` did not launch anything.
    #[tokio::test(flavor = "current_thread")]
    async fn a_forwarded_result_must_match_the_tool() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let peers = links_with_orbit("shape", None, Some(held_at(&url)));
        let refused = peers
            .call(PeerCall {
                environment_id: "environment:peer".into(),
                tool: "conn_thread_launch".into(),
                arguments: Map::new(),
                limits: conn_mcp::PeerLimits {
                    runtime_mode: "full-access".into(),
                    interaction_mode: "default".into(),
                },
                sender: None,
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, "orchestration_error");
        assert_eq!(
            refused.message,
            "The linked environment's answer did not match this version. Update both environments."
        );
    }

    /// The answer to a link card finishes, and frees the card, after the client that sent it
    /// went away mid-link.
    #[tokio::test(flavor = "current_thread")]
    async fn a_link_answer_outlives_its_client() {
        let (peers, thread) = links_with_a_running_thread("answer").await;
        let projection = peers
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread.as_str()))
            .await
            .unwrap();
        let run = &projection["runs"][0];
        let card = "turn-item:legacy-link-request";
        peers
            .engine
            .record_link_request(json!({
                "commandId": "seed-legacy-link-request", "threadId": thread,
                "runId": run["id"], "nodeId": run["rootNodeId"],
                "turnItemId": card, "reason": "test", "linkStatus": "pending",
            }))
            .await
            .unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer = silent_peer(counter.clone(), counter.clone()).await;
        let answer = json!({"threadId": thread, "turnItemId": card, "answer": {
            "type": "link", "urls": [peer], "access": "auto", "pairingCode": "ABCDEFGHJKLM",
        }});
        // The client goes away while the peer is still being probed.
        let dropped =
            tokio::time::timeout(Duration::from_millis(100), peers.answer(answer.clone())).await;
        assert!(dropped.is_err(), "the answer was still linking");
        // The detached task records the outcome first and frees the card after; wait for both
        // within one deadline, then check each on its own.
        let mut status = String::new();
        let mut freed = false;
        for _ in 0..200 {
            let found = peers.read_card(&thread, card).await.unwrap().unwrap();
            status = found["linkStatus"].as_str().unwrap_or_default().to_owned();
            freed = crate::lock(&peers.answering).is_empty();
            if status != "pending" && freed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            status, "failed",
            "the outcome was recorded after the client left"
        );
        assert!(freed, "the card was freed");
    }

    /// Every address supplied is checked (`PeerLinks.link` probes them all); probes in flight
    /// at once are bounded.
    #[tokio::test(flavor = "current_thread")]
    async fn every_address_is_checked_and_probes_bounded() {
        let (peers, _) = links_with_a_running_thread("caps").await;
        let mut alternates: Vec<String> = (0..30)
            .map(|n| format!("http://127.0.0.1:{}", 20_000 + n))
            .collect();
        alternates.extend(alternates.clone());
        let refused = peers
            .link(LinkInput {
                url: "http://127.0.0.1:20000".into(),
                alternate_urls: Some(alternates),
                pairing_code: "X".into(),
                access: "auto".into(),
                expected_environment_id: Some("environment:peer".into()),
                expected_label: Some("Peer".into()),
            })
            .await
            .unwrap_err();
        assert_eq!(
            refused.message.matches("is this machine").count(),
            61,
            "{}",
            refused.message
        );
        let (open, most) = (
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let mut set = JoinSet::new();
        for _ in 0..40 {
            let url = silent_peer(open.clone(), most.clone()).await;
            let peers = peers.clone();
            set.spawn(async move { peers.probe(&url).await.is_err() });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            most.load(std::sync::atomic::Ordering::SeqCst) <= MAX_PROBES,
            "{} probes at once",
            most.load(std::sync::atomic::Ordering::SeqCst)
        );
        set.abort_all();
    }

    #[test]
    fn checks_which_addresses_may_receive_credentials() {
        assert_eq!(
            peer_origin("http://127.0.0.1:3773/x").unwrap(),
            "http://127.0.0.1:3773"
        );
        assert_eq!(
            peer_origin("http://10.44.0.7:3773").unwrap(),
            "http://10.44.0.7:3773"
        );
        assert_eq!(
            peer_origin("https://box.example.test").unwrap(),
            "https://box.example.test"
        );
        assert_eq!(
            peer_origin("http://box.tail1234.ts.net:3773").unwrap(),
            "http://box.tail1234.ts.net:3773"
        );
        let plain = peer_origin("http://192.168.1.5:3773").unwrap_err();
        assert_eq!(plain.reason, "unreachable");
        assert!(plain.message.contains("plain http"), "{}", plain.message);
        assert!(
            peer_origin("127.0.0.1:3773")
                .unwrap_err()
                .message
                .ends_with("is not an http or https address.")
        );
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("128.0.0.1"));
    }

    #[test]
    fn a_failed_legacy_link_does_not_offer_the_removed_tool() {
        let (notice, notification) = outcome_notice(
            &json!({"environmentId": "env-peer"}),
            &failed_outcome("peer unavailable"),
        );
        assert_eq!(
            notice,
            "Linking env-peer failed: peer unavailable. Use Orbit to manage node grants and sessions."
        );
        assert_eq!(notification["outcome"], "failed");
    }

    #[test]
    fn reads_sse_and_json_answers() {
        let sse = HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: b"event: message\ndata: {\"a\":1}\n\n".to_vec(),
            truncated: false,
        };
        assert_eq!(response_json(&sse), "{\"a\":1}");
    }

    // ---- Orbit-backed peers ----

    use crate::orbit_link::{Gateway, OrbitAccess, Transport};

    const PEER: &str = "environment:peer";

    /// Every Gateway path asked, in order.
    type Asked = Arc<std::sync::Mutex<Vec<String>>>;

    /// A Gateway that answers each path with `answer` after `delay`, recording the path.
    fn fake_gateway(
        asked: Asked,
        delay: Duration,
        answer: impl Fn(&str) -> Result<(u16, String), String> + Send + Sync + 'static,
    ) -> Transport {
        let answer = Arc::new(answer);
        Arc::new(move |_method, path| {
            asked.lock().unwrap().push(path.clone());
            let answer = answer.clone();
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                answer(&path)
            })
        })
    }

    /// A Gateway that lists nothing and holds a session `token` on `environment:peer` at `url`.
    fn held_at(url: &str) -> OrbitAccess {
        let url = url.to_owned();
        OrbitAccess::with_transport(fake_gateway(Arc::default(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Ok(listing(path, vec![], vec![]));
            }
            Ok((200, held_json(&url, "token")))
        }))
    }

    fn session_path() -> String {
        format!(
            "/api/v1/conn/environments/{}/session",
            conn_support::ids::encode_component(PEER)
        )
    }

    const HOLD_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
    const HOLD_PATH: &str = "/api/v1/operations/0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";

    /// The `conn.session_hold` Operation as the deployed Gateway sends it (every field, a UUID
    /// id, `error_code`), `status` at `poll_after_seconds: 1` while it runs.
    fn hold_operation_json(status: &str, error_code: Option<&str>) -> String {
        let running = matches!(status, "queued" | "running");
        json!({"data": {
            "id": HOLD_ID, "node": "dev", "kind": "conn.session_hold",
            "input": {"held_id": 1, "instance_id": 11, "consumer": "node:here"},
            "status": status,
            "result": if status == "succeeded" {
                json!({"instance_id": 11, "consumer": "node:here"})
            } else {
                Value::Null
            },
            "error": error_code.map(|code| format!("{code}: details")),
            "error_code": error_code,
            "created_at": "2026-12-01T00:00:00+00:00",
            "finished_at": if running { Value::Null } else { json!("2026-12-01T00:00:01+00:00") },
            "poll_after_seconds": if running { json!(1) } else { Value::Null },
            "progress": []
        }})
        .to_string()
    }

    fn held_json(url: &str, token: &str) -> String {
        json!({"data": {"environment_id": PEER, "url": url, "pairing_id": 1,
            "token_type": "Bearer", "access_token": token,
            "expires_at": "2099-01-01T00:00:00.000Z"}, "meta": {}})
        .to_string()
    }

    /// A `GET /api/v1/nodes` row: a host Node whose Conn server is `id` at `url`.
    fn orbit_row(id: &str, label: &str, url: &str) -> Value {
        json!({"name": label, "host": "10.44.0.9", "roles": [], "online": true,
            "conn": {"environment_id": id, "label": label, "url": url,
                "is_primary_agent": false}})
    }

    /// Whether `path` is one of Orbit's two environment lists.
    fn is_listing(path: &str) -> bool {
        path.starts_with("/api/v1/nodes?") || path.starts_with("/api/v1/instances?")
    }

    /// Orbit's answer to a list: `nodes` on the Node list, `instances` on the Instance list.
    fn listing(path: &str, nodes: Vec<Value>, instances: Vec<Value>) -> (u16, String) {
        let rows = if path.starts_with("/api/v1/nodes?") {
            nodes
        } else {
            instances
        };
        (
            200,
            json!({"data": rows, "meta": {"next_cursor": null}}).to_string(),
        )
    }

    /// Peer links on a fresh state folder, with `settings` when given and `orbit`.
    fn links_with_orbit(
        name: &str,
        settings: Option<&str>,
        orbit: Option<OrbitAccess>,
    ) -> Arc<PeerLinks> {
        let dir =
            std::env::temp_dir().join(format!("conn-peers-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(settings) = settings {
            std::fs::write(dir.join("settings.json"), settings).unwrap();
        }
        let environment = Arc::new(
            Environment::load(&dir, Some("Here".into()), dir.clone(), Default::default()).unwrap(),
        );
        let engine: Arc<dyn Engine> = Arc::new(
            conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                dir.join("engine.sqlite"),
            ))
            .unwrap(),
        );
        PeerLinks::with_orbit(environment, engine, orbit)
    }

    /// A loopback peer answering as `environment:peer`: `POST /mcp` takes only a bearer in
    /// `accepted`, and every bearer it was sent is recorded.
    async fn orbit_peer(
        accepted: Arc<std::sync::Mutex<HashSet<String>>>,
        sent: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> String {
        let (url, _) = fake_peer_auth(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                "content": [{"type": "text", "text": "{}"}]}})
            }),
            Arc::new(move |bearer| {
                sent.lock().unwrap().push(bearer.to_owned());
                accepted.lock().unwrap().contains(bearer)
            }),
        )
        .await;
        url
    }

    fn accepting(tokens: &[&str]) -> Arc<std::sync::Mutex<HashSet<String>>> {
        Arc::new(std::sync::Mutex::new(
            tokens.iter().map(|t| (*t).to_owned()).collect(),
        ))
    }

    fn workflow_stop() -> PeerCall {
        PeerCall {
            environment_id: PEER.into(),
            tool: "conn_workflow_stop".into(),
            arguments: Map::new(),
            limits: conn_mcp::PeerLimits {
                runtime_mode: "full-access".into(),
                interaction_mode: "default".into(),
            },
            sender: None,
        }
    }

    async fn store_link(peers: &Arc<PeerLinks>, url: String, expires_at_ms: u64) {
        let now = now_ms();
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: PEER.into(),
                    secret_name: "peer-link-test".into(),
                    label: "Old name".into(),
                    urls: vec![url],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"token").unwrap();
    }

    fn dead_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    fn session_reads(asked: &Asked) -> usize {
        let path = session_path();
        asked.lock().unwrap().iter().filter(|p| **p == path).count()
    }

    /// `conn_environment_links` lists what Orbit lists for this Node, without this
    /// environment, once per environment, at Orbit's live address and name. A stored link is
    /// not listed there, whether Orbit lists its environment or not. The `peerLinks.list`
    /// method keeps to stored links, as records, and never asks Orbit.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_environments_are_listed_without_stored_links() {
        let asked: Asked = Arc::default();
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let dead = dead_url();
        let own = Arc::new(std::sync::Mutex::new(String::new()));
        let own_id = own.clone();
        let listed_url = url.clone();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
            assert!(is_listing(path), "{path}");
            let asleep = json!({"id": 9, "name": "Asleep", "status": "active",
                "power": "asleep", "project": "conn",
                "conn": {"environment_id": "environment:asleep", "url": dead}});
            let own = own_id.lock().unwrap().clone();
            Ok(listing(
                path,
                vec![
                    orbit_row(PEER, "Peer from Orbit", &listed_url),
                    orbit_row(&own, "Here", "https://here.test"),
                    json!({"name": "no-server", "conn": null}),
                    json!({"environment_id": "environment:odd"}),
                ],
                vec![
                    asleep,
                    json!({"id": 10, "name": "off", "status": "active", "conn": null}),
                ],
            ))
        });
        let peers = links_with_orbit(
            "orbit-list",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        *own.lock().unwrap() = peers.own_id().to_owned();
        let now = now_ms();
        // An expired stored link to the same environment, at an old address.
        store_link(&peers, dead_url(), now - 1).await;
        // A stored link Orbit does not list.
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: "environment:manual".into(),
                    secret_name: "peer-link-manual".into(),
                    label: "Manual".into(),
                    urls: vec!["http://127.0.0.1:9".into()],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms: now - 1,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        let links = peers.list().await.unwrap();
        let ids: Vec<&str> = links
            .iter()
            .map(|l| l["environmentId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["environment:asleep", PEER]);
        let peer = &links[1];
        assert_eq!(peer["status"], "reachable");
        assert_eq!(peer["label"], "Peer", "the environment's own name");
        assert_eq!(peer["access"], "full-access");
        assert_eq!(peer["lastError"], Value::Null);
        assert_eq!(peer["urls"], json!([url]));
        let asleep = &links[0];
        assert_eq!(asleep["status"], "unreachable");
        assert!(
            asleep["lastError"].as_str().unwrap().contains("asleep"),
            "{asleep}"
        );
        // The tool's answer keeps to its output schema.
        let shown: Vec<Value> = links
            .iter()
            .map(|l| {
                json!({"environmentId": l["environmentId"], "label": l["label"],
                    "status": l["status"], "access": l["access"],
                    "expiresAt": l["expiresAt"], "lastError": l["lastError"]})
            })
            .collect();
        assert!(conn_mcp::tool_result_matches(
            "conn_environment_links",
            &json!({"environmentId": peers.own_id(), "links": shown, "notListed": ""}),
        ));
        asked.lock().unwrap().clear();
        let stored = peers.list_links().await.unwrap();
        assert_eq!(stored.len(), 2);
        assert!(
            asked.lock().unwrap().is_empty(),
            "peerLinks.list asked Orbit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stored_link_listing_keeps_metadata_with_a_cached_held_session() {
        for expired in [false, true] {
            let (url, probes) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
            let asked: Asked = Arc::default();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                assert_eq!(path, session_path());
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "stored-list-held",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let expires = if expired {
                now_ms() - 1
            } else {
                now_ms() + 60_000
            };
            store_link(&peers, dead_url(), expires).await;
            let stored = peers.read_rows().await.unwrap()[0].to_link();
            peers.orbit_session(PEER, None).await.unwrap();
            asked.lock().unwrap().clear();
            let probes_before = probes.load(std::sync::atomic::Ordering::SeqCst);

            let links = peers.list_links().await.unwrap();

            assert_eq!(links.len(), 1);
            let mut expected = stored;
            expected["status"] = json!(if expired { "expired" } else { "unreachable" });
            assert_eq!(
                links[0], expected,
                "stored metadata must not use the held session"
            );
            assert!(
                asked.lock().unwrap().is_empty(),
                "stored listing asked Orbit"
            );
            assert_eq!(
                probes.load(std::sync::atomic::Ordering::SeqCst),
                probes_before,
                "stored listing probed the held URL"
            );
        }
    }

    /// A session an earlier call read is not a listing: when Orbit leaves the environment out
    /// or does not answer, `conn_environment_links` lists nothing, probes nothing, and the
    /// stored link stays as it was.
    #[tokio::test(flavor = "current_thread")]
    async fn environment_listing_shows_only_what_orbit_lists() {
        for gateway_fails in [false, true] {
            let (url, probes) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
            let asked: Asked = Arc::default();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if is_listing(path) {
                    return if gateway_fails {
                        Err("connection refused".into())
                    } else {
                        Ok(listing(path, vec![], vec![]))
                    };
                }
                assert_eq!(path, session_path());
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "environment-list-held",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, dead_url(), now_ms() + 60_000).await;
            let stored = peers.read_rows().await.unwrap()[0].to_link();
            peers.orbit_session(PEER, None).await.unwrap();
            asked.lock().unwrap().clear();
            let probes_before = probes.load(std::sync::atomic::Ordering::SeqCst);

            let links = peers.list().await.unwrap();

            assert!(links.is_empty(), "{links:?}");
            assert_eq!(
                probes.load(std::sync::atomic::Ordering::SeqCst),
                probes_before,
                "a listing probed a session an earlier call read"
            );
            // Only Orbit's lists are read; a failed one ends the listing early.
            let asked = asked.lock().unwrap().clone();
            assert!(asked.contains(&"/api/v1/nodes?limit=200".to_owned()));
            assert!(asked.iter().all(|p| is_listing(p)), "{asked:?}");
            if !gateway_fails {
                assert_eq!(asked.len(), 2, "{asked:?}");
            }
            assert_eq!(peers.read_rows().await.unwrap()[0].to_link(), stored);
        }
    }

    /// A Gateway that does not answer lists nothing to call: a stored link stays a record,
    /// shown only by `peerLinks.list`.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unreachable_gateway_lists_no_stored_links() {
        let transport = fake_gateway(Arc::default(), Duration::ZERO, |_| {
            Err("connection refused".into())
        });
        let peers = links_with_orbit(
            "orbit-down",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        assert!(peers.list().await.unwrap().is_empty());
        let stored = peers.list_links().await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0]["environmentId"], PEER);
        assert_eq!(stored[0]["status"], "expired");
    }

    /// A call reads this Node's held session from Orbit, at once (200) or after its Operation
    /// (202, then 200), and checks that the address answers as that environment. Nothing is
    /// kept: the next call reads Orbit again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_call_uses_orbits_held_session() {
        for operation in [false, true] {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let url = orbit_peer(accepting(&["held-1"]), sent.clone()).await;
            let asked: Asked = Arc::default();
            let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let listed = url.clone();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if path == HOLD_PATH {
                    return Ok((200, hold_operation_json("succeeded", None)));
                }
                if is_listing(path) {
                    return Ok(listing(
                        path,
                        vec![orbit_row(PEER, "Peer", &listed)],
                        vec![],
                    ));
                }
                assert_eq!(path, session_path());
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if operation && n == 0 {
                    return Ok((202, hold_operation_json("running", None)));
                }
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "orbit-call",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
            assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
            let expected: &[&str] = if operation {
                &["session", HOLD_PATH, "session", "session"]
            } else {
                &["session", "session"]
            };
            let got: Vec<String> = asked
                .lock()
                .unwrap()
                .iter()
                .filter(|p| !is_listing(p))
                .map(|p| {
                    if *p == session_path() {
                        "session".into()
                    } else {
                        p.clone()
                    }
                })
                .collect();
            assert_eq!(got, expected, "operation {operation}");
            assert!(sent.lock().unwrap().iter().all(|b| b == "held-1"));
            let info = peers.info(PEER).await.unwrap().unwrap();
            assert_eq!(info.label, "Peer");
            assert_eq!(info.access, "full-access");
        }
    }

    /// Orbit's address must answer as the environment asked for before its bearer goes there.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_goes_only_to_the_environment_it_names() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        let (url, _) = fake_peer_auth(
            vec![(200, other.to_string())],
            Arc::new(|_| json!({})),
            Arc::new({
                let sent = sent.clone();
                move |bearer| {
                    sent.lock().unwrap().push(bearer.to_owned());
                    true
                }
            }),
        )
        .await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-wrong",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert_eq!(refused.code, "orchestration_error");
        assert!(
            refused.message.contains("answers as"),
            "{}",
            refused.message
        );
        assert!(sent.lock().unwrap().is_empty(), "the bearer left");
    }

    /// A stored link is never a way in. Its token is never sent, whether the link is live,
    /// expired, or Orbit refuses: Orbit's held session alone goes, and the stored row and its
    /// secret stay as they were.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stored_link_is_never_sent() {
        for case in ["live", "expired", "orbit-refuses", "no-orbit"] {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            // The peer would take the stored link's token.
            let url = orbit_peer(accepting(&["token", "held-1"]), sent.clone()).await;
            let asked: Asked = Arc::default();
            let held_url = url.clone();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if is_listing(path) {
                    return Ok(listing(path, vec![], vec![]));
                }
                if case == "orbit-refuses" {
                    return Ok((
                        403,
                        json!({"error": {"code": "node_access.required", "message": "refused"}})
                            .to_string(),
                    ));
                }
                Ok((200, held_json(&held_url, "held-1")))
            });
            let orbit = (case != "no-orbit").then(|| OrbitAccess::with_transport(transport));
            let peers = links_with_orbit(
                "orbit-no-link",
                Some(r#"{"linkedEnvironmentsEnabled":true}"#),
                orbit,
            );
            let now = now_ms();
            let ends = if case == "expired" {
                now - 1
            } else {
                now + 60_000
            };
            store_link(&peers, url.clone(), ends).await;
            let row = peers.read_rows().await.unwrap()[0].to_link();
            let answer = peers.call(workflow_stop()).await;
            let sent = sent.lock().unwrap().clone();
            assert!(!sent.iter().any(|b| b == "token"), "{case}: {sent:?}");
            match case {
                "orbit-refuses" => {
                    assert_eq!(answer.unwrap_err().code, "capability_denied", "{case}");
                    assert!(sent.is_empty(), "{case}: {sent:?}");
                }
                "no-orbit" => {
                    let refused = answer.unwrap_err();
                    assert_eq!(refused.code, "invalid_request", "{case}");
                    assert!(
                        refused.message.contains("only through Orbit"),
                        "{refused:?}"
                    );
                    assert!(sent.is_empty(), "{case}: {sent:?}");
                }
                _ => {
                    assert_eq!(answer.unwrap(), json!({}), "{case}");
                    assert!(sent.iter().all(|b| b == "held-1"), "{case}: {sent:?}");
                }
            }
            let expected_reads = usize::from(case != "no-orbit");
            assert_eq!(session_reads(&asked), expected_reads, "{case}");
            assert_eq!(peers.read_rows().await.unwrap()[0].to_link(), row, "{case}");
            assert_eq!(
                conn_support::secret_store::read(&peers.secrets_dir, "peer-link-test").unwrap(),
                Some(b"token".to_vec()),
                "{case}"
            );
        }
    }

    /// A 401 from the target reads Orbit once more. The same refused token from Orbit ends the
    /// call without sending it again; a rotated token gets one more try; a second 401 ends
    /// the call. Never a third read or a third send.
    #[tokio::test(flavor = "current_thread")]
    async fn a_target_401_gets_one_bounded_orbit_read() {
        for case in ["same-token", "rotated", "rotated-refused"] {
            let accepted = match case {
                "rotated" => accepting(&["held-2"]),
                _ => accepting(&[]),
            };
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let url = orbit_peer(accepted, sent.clone()).await;
            let asked: Asked = Arc::default();
            let transport = counting_gateway(
                asked.clone(),
                |_| Duration::ZERO,
                move |_, n| {
                    let token = if case == "same-token" {
                        "held-1".to_owned()
                    } else {
                        format!("held-{}", n + 1)
                    };
                    Ok((200, held_json(&url, &token)))
                },
            );
            let peers = links_with_orbit(
                "orbit-401",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let answer = peers.call(workflow_stop()).await;
            assert_eq!(session_reads(&asked), 2, "{case}");
            let sent = sent.lock().unwrap().clone();
            match case {
                "rotated" => {
                    assert_eq!(answer.unwrap(), json!({}), "{case}");
                    assert_eq!(sent.first().map(String::as_str), Some("held-1"));
                    assert!(sent[1..].iter().all(|b| b == "held-2"), "{sent:?}");
                }
                "same-token" => {
                    let refused = answer.unwrap_err();
                    assert_eq!(refused.code, "capability_denied", "{case}");
                    assert!(refused.message.contains("same session"), "{refused:?}");
                    assert_eq!(sent, ["held-1"], "the refused token was sent again");
                }
                _ => {
                    let refused = answer.unwrap_err();
                    assert_eq!(refused.code, "capability_denied", "{case}");
                    assert!(refused.message.contains("fresh session"), "{refused:?}");
                    assert_eq!(sent, ["held-1", "held-2"], "{case}");
                }
            }
        }
    }

    /// Orbit that does not answer, answers late, answers in a shape it cannot read, or
    /// refuses with any 4xx or 5xx never authorizes a call: nothing goes to the target, and a
    /// stored link to it is neither used nor written.
    #[tokio::test(flavor = "current_thread")]
    async fn no_orbit_answer_but_a_held_session_authorizes() {
        type Case = (
            &'static str,
            Result<(u16, String), String>,
            Duration,
            &'static str,
        );
        let cases: Vec<Case> = vec![
            (
                "unreachable",
                Err("connection refused".into()),
                Duration::ZERO,
                "orchestration_error",
            ),
            (
                "late",
                Ok((200, String::new())),
                Duration::from_secs(5),
                "orchestration_error",
            ),
            (
                "malformed",
                Ok((200, "{\"data\": {\"access".into())),
                Duration::ZERO,
                "orchestration_error",
            ),
            (
                "401",
                Ok((
                    401,
                    json!({"error": {"code": "auth.unauthenticated", "message": "refused"}})
                        .to_string(),
                )),
                Duration::ZERO,
                "orchestration_error",
            ),
            (
                "403",
                Ok((
                    403,
                    json!({"error": {"code": "node_access.required", "message": "refused"}})
                        .to_string(),
                )),
                Duration::ZERO,
                "capability_denied",
            ),
            (
                "404",
                Ok((
                    404,
                    json!({"error": {"code": "resource.not_found", "message": "refused"}})
                        .to_string(),
                )),
                Duration::ZERO,
                "invalid_request",
            ),
            (
                "500",
                Ok((
                    500,
                    json!({"error": {"code": "server.error", "message": "refused"}}).to_string(),
                )),
                Duration::ZERO,
                "orchestration_error",
            ),
            (
                "503",
                Ok((503, String::new())),
                Duration::ZERO,
                "orchestration_error",
            ),
        ];
        for (case, answer, delay, code) in cases {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let url = orbit_peer(accepting(&["token"]), sent.clone()).await;
            let transport = fake_gateway(Arc::default(), delay, move |path| {
                if is_listing(path) {
                    return Ok(listing(path, vec![], vec![]));
                }
                answer.clone()
            });
            let peers = links_with_orbit(
                "orbit-no-answer",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, url, now_ms() + 60_000).await;
            let row = peers.read_rows().await.unwrap()[0].to_link();
            if case == "late" {
                // The caller's own deadline ends the wait; nothing authorizes past it.
                let refused = peers
                    .orbit_session_within(PEER, None, Some(Duration::from_millis(300)))
                    .await
                    .err()
                    .expect("out of time");
                assert!(refused.message.contains("in time"), "{refused:?}");
                let Answered::Failed(failed) = unresolved(refused) else {
                    panic!("{case}: not a failure");
                };
                assert_eq!(failed.code, code, "{case}");
            } else {
                let refused = peers.call(workflow_stop()).await.unwrap_err();
                assert_eq!(refused.code, code, "{case}: {}", refused.message);
            }
            assert!(sent.lock().unwrap().is_empty(), "{case}: a bearer was sent");
            assert_eq!(peers.read_rows().await.unwrap()[0].to_link(), row, "{case}");
            assert!(crate::lock(&peers.fetching).is_empty(), "{case}: slot left");
        }
    }

    /// An environment this machine does not reach points the agent at `conn_environment_links`
    /// and its `environmentId`, never at Orbit's session tools, which a model cannot call.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unknown_environment_points_at_the_links_tool() {
        let peers = links_with_orbit(
            "unknown-env",
            Some(r#"{"linkedEnvironmentsEnabled":true}"#),
            None,
        );
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert!(
            refused
                .message
                .contains("environmentId from conn_environment_links"),
            "{}",
            refused.message
        );
        for stale in ["conn-environment-session", "conn-environment-list"] {
            assert!(!refused.message.contains(stale), "{}", refused.message);
        }
    }

    /// Every call reads Orbit, so a session Orbit rotates is used at once. A session the
    /// environment stops taking (401) is read again from Orbit once, and a rotated one goes.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_held_session_is_read_again() {
        let accepted = accepting(&["held-1"]);
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepted.clone(), sent.clone()).await;
        let asked: Asked = Arc::default();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |_| {
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok((200, held_json(&url, &format!("held-{n}"))))
        });
        let peers = links_with_orbit(
            "orbit-again",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        peers.call(workflow_stop()).await.unwrap();
        // Orbit rotates the session: read 2 hands out held-2, which the environment refuses;
        // read 3 hands out held-3, which it takes.
        *accepted.lock().unwrap() = ["held-3".to_owned()].into();
        sent.lock().unwrap().clear();
        peers.call(workflow_stop()).await.unwrap();
        assert_eq!(session_reads(&asked), 3);
        let sent = sent.lock().unwrap().clone();
        assert_eq!(sent.first().map(String::as_str), Some("held-2"));
        assert!(sent[1..].iter().all(|b| b == "held-3"), "{sent:?}");
    }

    /// Orbit may hand out a held session without an end (`"expires_at": null`). It is used
    /// with the latest end the wire allows, and still read again for every call.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_without_an_end_is_read_for_every_call() {
        let url = orbit_peer(accepting(&["held-1", "held-2"]), Arc::default()).await;
        let asked: Asked = Arc::default();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Ok(listing(path, vec![], vec![]));
            }
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok((
                200,
                json!({"data": {"environment_id": PEER, "url": url, "token_type": "Bearer",
                    "access_token": format!("held-{n}"), "expires_at": null}})
                .to_string(),
            ))
        });
        let peers = links_with_orbit(
            "orbit-open-ended",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        peers.call(workflow_stop()).await.unwrap();
        peers.call(workflow_stop()).await.unwrap();
        assert_eq!(
            session_reads(&asked),
            2,
            "an open-ended session is not kept"
        );
        let resolved = peers.resolve(PEER).await.unwrap();
        assert_eq!(resolved.expires_at_ms, crate::orbit_link::NO_EXPIRY_MS);
        assert_eq!(session_reads(&asked), 3);
    }

    /// Callers for one environment with no session in memory share one Gateway read.
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_calls_share_one_gateway_read() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::from_millis(200), move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-once",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let mut set = JoinSet::new();
        for _ in 0..8 {
            let peers = peers.clone();
            set.spawn(async move { peers.resolve(PEER).await.map(|r| r.url) });
        }
        while let Some(done) = set.join_next().await {
            assert!(done.unwrap().is_ok());
        }
        assert_eq!(session_reads(&asked), 1);
        // Once that read ended, its result serves no one: the next caller reads again.
        assert!(peers.resolve(PEER).await.is_ok());
        assert_eq!(session_reads(&asked), 2);
    }

    /// Withdrawal while a read is in flight: the read admitted before it may finish and serve
    /// the callers that overlap it, and only them. Every call after it reads Orbit again and
    /// is refused; nothing more goes to the target.
    #[tokio::test(flavor = "current_thread")]
    async fn an_admitted_read_serves_only_its_overlap() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepting(&["held-1"]), sent.clone()).await;
        let asked: Asked = Arc::default();
        let release = Arc::new(tokio::sync::Notify::new());
        let withdrawn = Arc::new(AtomicBool::new(false));
        let (gate, revoked) = (release.clone(), withdrawn.clone());
        let transport: Transport = {
            let asked = asked.clone();
            Arc::new(move |_method, path| {
                let n = {
                    let mut asked = asked.lock().unwrap();
                    asked.push(path.clone());
                    asked.iter().filter(|p| **p == path).count() - 1
                };
                let (gate, revoked, url) = (gate.clone(), revoked.clone(), url.clone());
                Box::pin(async move {
                    // The first read was admitted: it is held open until released.
                    if n == 0 {
                        gate.notified().await;
                        return Ok((200, held_json(&url, "held-1")));
                    }
                    if revoked.load(Ordering::SeqCst) {
                        return Ok((
                            403,
                            json!({"error": {"code": "node_access.required", "message": "refused"}}).to_string(),
                        ));
                    }
                    Ok((200, held_json(&url, "held-1")))
                })
            })
        };
        let peers = links_with_orbit(
            "orbit-overlap",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let first = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.call(workflow_stop()).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let overlapping = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.call(workflow_stop()).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        withdrawn.store(true, Ordering::SeqCst);
        release.notify_one();
        assert_eq!(first.await.unwrap().unwrap(), json!({}));
        assert_eq!(overlapping.await.unwrap().unwrap(), json!({}));
        assert_eq!(session_reads(&asked), 1, "the overlap shared one read");
        let before = sent.lock().unwrap().len();
        for _ in 0..3 {
            let refused = peers.call(workflow_stop()).await.unwrap_err();
            assert_eq!(refused.code, "capability_denied", "{}", refused.message);
        }
        assert_eq!(session_reads(&asked), 4, "every later call read Orbit");
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "a refused call reached the target"
        );
    }

    /// Orbit's refusals reach the agent as codes and our own words: never the Gateway's body
    /// and never a bearer.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_refusals_are_named_without_leaking() {
        let cases = [
            (
                "node_access.required",
                403,
                "capability_denied",
                "node access",
            ),
            (
                "peer.identity_unknown",
                403,
                "capability_denied",
                "node access",
            ),
            (
                "conn.environment_asleep",
                409,
                "orchestration_error",
                "asleep",
            ),
            (
                "conn.session_expired",
                409,
                "orchestration_error",
                "admin session",
            ),
            (
                "conn.environment_not_instance",
                409,
                "orchestration_error",
                "Update the Orbit Gateway",
            ),
            (
                "resource.not_found",
                404,
                "invalid_request",
                "Neither a link here nor Orbit",
            ),
            // An unknown code is text from outside: it never reaches the message.
            (
                "weird.leaked-code",
                409,
                "orchestration_error",
                "could not open a session",
            ),
        ];
        for (code, status, expected, words) in cases {
            let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
                Ok((
                    status,
                    json!({"status": status, "error": {"code": code,
                        "message": "leaked-secret-body Bearer sk-live-123"}})
                    .to_string(),
                ))
            });
            let peers = links_with_orbit(
                "orbit-refusal",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let refused = peers.call(workflow_stop()).await.unwrap_err();
            assert_eq!(refused.code, expected, "{code}");
            assert!(
                refused.message.contains(words),
                "{code}: {}",
                refused.message
            );
            assert!(
                !refused.message.contains("leaked")
                    && !refused.message.contains("sk-live")
                    && !refused.message.contains("weird"),
                "{code}: {}",
                refused.message
            );
        }
        // A read that ran out of time names the Operation it followed: a checked UUID.
        const OP: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
        let timeout = crate::orbit_link::session_failure(
            &HeldReadError::Hold(HoldError::TimedOut {
                operation_id: held_session::OperationId::parse(OP),
            }),
            PEER,
        );
        assert_eq!(timeout.reason, "orbit");
        assert!(
            timeout.message.contains(&format!("Operation {OP}")),
            "{}",
            timeout.message
        );
        assert!(held_session::OperationId::parse("7; leaked text").is_none());
        let unreachable = crate::orbit_link::session_failure(&HeldReadError::Unreachable, PEER);
        assert!(
            unreachable.message.contains("did not answer"),
            "{}",
            unreachable.message
        );
        // A held session never shows its bearer.
        let held = crate::orbit_link::HeldSession {
            url: "https://peer.test".into(),
            token: Secret::new("held-secret"),
            expires_at_ms: 0,
        };
        assert!(!format!("{held:?}").contains("held-secret"));
    }

    /// Linked environments is on where Orbit serves this server, unless the settings turn it
    /// off; a server Orbit does not serve keeps it off unless the settings turn it on. Orbit
    /// counts once it has registered this server, after start.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_turns_linked_environments_on_by_default() {
        let orbit = || {
            Some(OrbitAccess::with_transport(fake_gateway(
                Arc::default(),
                Duration::ZERO,
                |_| Err("unused".into()),
            )))
        };
        assert!(!links_with_orbit("on-none", None, None).enabled());
        assert!(
            links_with_orbit(
                "on-set",
                Some(r#"{"linkedEnvironmentsEnabled":true}"#),
                None
            )
            .enabled()
        );
        assert!(links_with_orbit("on-orbit", None, orbit()).enabled());
        assert!(
            !links_with_orbit(
                "on-off",
                Some(r#"{"linkedEnvironmentsEnabled":false}"#),
                orbit()
            )
            .enabled()
        );
        let later = links_with_orbit(
            "on-later",
            None,
            Some(OrbitAccess {
                gateway: Gateway::new(fake_gateway(Arc::default(), Duration::ZERO, |_| {
                    Err("unused".into())
                })),
                configured: false,
            }),
        );
        assert!(!later.enabled());
        assert!(later.orbit_gateway().await.is_none());
        later
            .environment
            .auth
            .issue_session(crate::auth::SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some(crate::thread_push::REGISTRATION_LABEL.into()),
                subject: None,
                ttl_ms: 60_000,
            })
            .unwrap();
        assert!(later.orbit_gateway().await.is_some());
        assert!(later.enabled());
    }

    /// A transport that answers each path with `answer(path, n)`, `n` counting the reads of
    /// that path from 0, after `delay(n)`.
    fn counting_gateway(
        asked: Asked,
        delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
        answer: impl Fn(&str, usize) -> Result<(u16, String), String> + Send + Sync + 'static,
    ) -> Transport {
        let (delay, answer) = (Arc::new(delay), Arc::new(answer));
        Arc::new(move |_method, path| {
            let n = {
                let mut asked = asked.lock().unwrap();
                let n = asked.iter().filter(|p| **p == path).count();
                asked.push(path.clone());
                n
            };
            let (delay, answer) = (delay.clone(), answer.clone());
            Box::pin(async move {
                let wait = delay(n);
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                answer(&path, n)
            })
        })
    }

    /// A held session in memory is used only while its address still answers as its
    /// environment: when another server takes the address, the bearer never goes there.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_never_goes_to_a_new_server_at_its_address() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        let recorded = sent.clone();
        // The first probe answers as the peer; every later one as another server.
        let (url, _) = fake_peer_auth(
            vec![
                (200, good_descriptor().to_string()),
                (200, other.to_string()),
            ],
            Arc::new(|_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "content": [{"type": "text", "text": "{}"}]}})
            }),
            Arc::new(move |bearer| {
                recorded.lock().unwrap().push(bearer.to_owned());
                true
            }),
        )
        .await;
        let held_url = url.clone();
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&held_url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-moved",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        let before = sent.lock().unwrap().len();
        assert!(before > 0);
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert!(
            refused.message.contains("answers as"),
            "{}",
            refused.message
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "the new server got a request"
        );
    }

    /// Callers that come while a Gateway read runs share its failure too, at once; a call
    /// after it reads again.
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_failures_share_one_gateway_read() {
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::from_millis(300), |_| {
            Ok((
                403,
                json!({"error": {"code": "node_access.required",
                    "message": "This Node has no node access."}})
                .to_string(),
            ))
        });
        let peers = links_with_orbit(
            "orbit-fail-once",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let started = std::time::Instant::now();
        let mut set = JoinSet::new();
        for _ in 0..6 {
            let peers = peers.clone();
            set.spawn(async move { peers.resolve(PEER).await.err().map(|e| e.reason) });
        }
        while let Some(done) = set.join_next().await {
            assert_eq!(done.unwrap(), Some("node_access"));
        }
        assert_eq!(session_reads(&asked), 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waiters read one after another: {:?}",
            started.elapsed()
        );
        assert!(crate::lock(&peers.fetching).is_empty());
        assert!(peers.resolve(PEER).await.is_err());
        assert_eq!(session_reads(&asked), 2, "a later call reads again");
    }

    /// A caller that goes away mid-read frees those waiting on it: one of them reads again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_read_frees_its_waiters() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let asked: Asked = Arc::default();
        let transport = counting_gateway(
            asked.clone(),
            |n| {
                if n == 0 {
                    Duration::from_secs(60)
                } else {
                    Duration::ZERO
                }
            },
            move |_, _| Ok((200, held_json(&url, "held-1"))),
        );
        let peers = links_with_orbit(
            "orbit-dropped",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let leader = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waiter = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        leader.abort();
        let done = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the waiter was left hanging")
            .unwrap();
        assert!(done);
        assert_eq!(session_reads(&asked), 2);
    }

    /// The listing, `/mcp`'s preflight and calls agree: what Orbit lists, at full access,
    /// never a stored link's narrower access. Where Orbit lists nothing, neither the listing
    /// nor the preflight knows the environment, and a call still asks Orbit. Forgetting the
    /// stored link changes nothing calls use.
    #[tokio::test(flavor = "current_thread")]
    async fn listing_preflight_and_calls_agree() {
        for listed in [true, false] {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let url = orbit_peer(accepting(&["token", "held-1"]), sent.clone()).await;
            let (held_url, listed_url) = (url.clone(), url.clone());
            let asked: Asked = Arc::default();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if is_listing(path) {
                    let rows = if listed {
                        vec![orbit_row(PEER, "Peer", &listed_url)]
                    } else {
                        vec![]
                    };
                    return Ok(listing(path, rows, vec![]));
                }
                Ok((200, held_json(&held_url, "held-1")))
            });
            let peers = links_with_orbit(
                "orbit-agree",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, url, now_ms() + 60_000).await;
            let mcp = McpPeers(peers.clone());
            let shown = mcp.get(PEER).await.unwrap();
            let entries = peers.list().await.unwrap();
            if listed {
                assert_eq!(shown.unwrap().access, "full-access");
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0]["access"], "full-access");
            } else {
                assert_eq!(shown, None);
                assert!(entries.is_empty(), "{entries:?}");
            }
            peers.call(workflow_stop()).await.unwrap();
            assert!(peers.unlink(PEER).await.unwrap());
            peers.call(workflow_stop()).await.unwrap();
            assert_eq!(session_reads(&asked), 2, "listed {listed}");
            let sent = sent.lock().unwrap().clone();
            assert!(sent.iter().all(|b| b == "held-1"), "{sent:?}");
        }
    }

    /// A peer that echoes the bearer it was sent never gets it into the answer or the stored
    /// link's last error.
    #[tokio::test(flavor = "current_thread")]
    async fn an_echoed_bearer_is_struck_out() {
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|name| match name {
                "conn_workflow_stop" => json!({"jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32000, "message": "bad bearer sekrit-bearer"}}),
                _ => json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                    "content": [{"type": "text", "text": "denied sekrit-bearer"}]}}),
            }),
        )
        .await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "sekrit-bearer")))
        });
        let peers = links_with_orbit("echo", None, Some(OrbitAccess::with_transport(transport)));
        store_link(&peers, dead_url(), now_ms() + 60_000).await;
        for tool in ["conn_workflow_stop", "conn_thread_read"] {
            let refused = peers
                .call(PeerCall {
                    tool: tool.into(),
                    ..workflow_stop()
                })
                .await
                .unwrap_err();
            assert!(
                !refused.message.contains("sekrit"),
                "{tool}: {}",
                refused.message
            );
            assert!(
                refused.message.contains("<redacted>"),
                "{tool}: {}",
                refused.message
            );
        }
        let row = peers.read_row(PEER).await.unwrap().unwrap();
        assert_eq!(row.last_error, None, "a call wrote the stored link");
        let file = std::fs::read_to_string(&peers.file).unwrap();
        assert!(!file.contains("sekrit"), "{file}");
    }

    /// The `t3_*` name a pre-rename peer needs does not buy a second fresh session: one per
    /// call, whichever name the tool goes by.
    #[tokio::test(flavor = "current_thread")]
    async fn one_fresh_session_per_call_across_tool_names() {
        let accepted = accepting(&["held-2"]);
        let taken = accepted.clone();
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let recorded = sent.clone();
        let (url, _) = fake_peer_auth(
            vec![(200, good_descriptor().to_string())],
            Arc::new(move |name| {
                // The peer knows only `t3_*` names, and stops taking the session right after.
                taken.lock().unwrap().clear();
                json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                    "message": format!("Tool '{name}' not found")}})
            }),
            Arc::new(move |bearer| {
                recorded.lock().unwrap().push(bearer.to_owned());
                accepted.lock().unwrap().contains(bearer)
            }),
        )
        .await;
        let asked: Asked = Arc::default();
        let transport = counting_gateway(
            asked.clone(),
            |_| Duration::ZERO,
            move |_, n| Ok((200, held_json(&url, &format!("held-{}", n + 1)))),
        );
        let peers = links_with_orbit(
            "orbit-budget",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert_eq!(refused.code, "capability_denied");
        assert!(
            refused.message.contains("fresh session"),
            "{}",
            refused.message
        );
        assert_eq!(session_reads(&asked), 2, "one read, one refresh, no more");
    }

    /// A held session expiring at `expires_at_ms`, for `environment:peer` at `url`.
    fn held_json_ending(url: &str, token: &str, expires_at_ms: u64) -> String {
        json!({"data": {"environment_id": PEER, "url": url, "pairing_id": 1,
            "token_type": "Bearer", "access_token": token,
            "expires_at": iso_from_ms(expires_at_ms)}, "meta": {}})
        .to_string()
    }

    /// A token that has ended is never put on the wire: not by a call, not when a waiter gets
    /// it late from a shared Gateway read.
    #[tokio::test(flavor = "current_thread")]
    async fn an_ended_token_is_never_sent() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepting(&["held-1"]), sent.clone()).await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, |_| Err("unused".into()));
        let peers = links_with_orbit(
            "orbit-ended",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let ended = Held {
            url: url.clone(),
            token: Secret::new("held-1"),
            expires_at_ms: now_ms() - 1,
        };
        // A call with it sends nothing.
        let outcome = peers
            .call_at(&workflow_stop(), "conn_workflow_stop", &ended.resolved())
            .await;
        assert!(matches!(outcome, Err(Attempt::Unauthorized)));
        // A waiter that gets it from a read that already ended refuses it.
        let (sender, receiver) = tokio::sync::watch::channel(Some(ReadEnd {
            fetched: Ok(ended),
            timed_out: false,
        }));
        crate::lock(&peers.fetching).insert(PEER.to_owned(), receiver);
        let refused = peers.orbit_session(PEER, None).await.err().unwrap();
        assert!(
            refused.message.contains("ended before it was used"),
            "{}",
            refused.message
        );
        drop(sender);
        assert!(sent.lock().unwrap().is_empty(), "an ended token was sent");
        assert!(asked.lock().unwrap().is_empty());
    }

    /// A Gateway read still running when the stored link changes serves its caller, and is
    /// kept for no one after it: the next call reads again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_read_running_during_unlink_keeps_nothing() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::from_millis(300), move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-unlink-race",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let reading = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        peers.unlink(PEER).await.unwrap();
        assert!(reading.await.unwrap(), "the call still got its session");
        assert!(peers.resolve(PEER).await.is_ok());
        assert_eq!(session_reads(&asked), 2, "the read was kept");
    }

    /// `/mcp`'s preflight never reads a stored link: Orbit's listing answers, at full access.
    #[tokio::test(flavor = "current_thread")]
    async fn preflight_skips_a_link_without_its_token() {
        let transport = fake_gateway(Arc::default(), Duration::ZERO, |path| {
            assert!(is_listing(path), "{path}");
            Ok(listing(
                path,
                vec![orbit_row(PEER, "Peer", "https://peer.test")],
                vec![],
            ))
        });
        let peers = links_with_orbit(
            "orbit-no-token",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() + 60_000).await;
        conn_support::secret_store::remove(&peers.secrets_dir, "peer-link-test").unwrap();
        let info = McpPeers(peers.clone()).get(PEER).await.unwrap().unwrap();
        assert_eq!(info.access, "full-access");
        // Without Orbit, a stored link, with its token or without, is no way in.
        let alone = links_with_orbit("no-token-alone", None, None);
        store_link(&alone, dead_url(), now_ms() + 60_000).await;
        assert_eq!(McpPeers(alone.clone()).get(PEER).await.unwrap(), None);
        conn_support::secret_store::remove(&alone.secrets_dir, "peer-link-test").unwrap();
        assert_eq!(McpPeers(alone).get(PEER).await.unwrap(), None);
    }

    /// While Orbit does not answer a listing, the listing shows nothing, though a call that
    /// Orbit authorizes still goes through: a session read for a call is not a listing.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_listing_shows_no_session_a_call_used() {
        let (url, probes) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let held_url = url.clone();
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Err("down".into());
            }
            Ok((200, held_json(&held_url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-list-held",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        let before = probes.load(std::sync::atomic::Ordering::SeqCst);
        assert!(peers.list().await.unwrap().is_empty());
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), before);
    }

    /// A failure that echoes the bearer reaches neither the answer nor `peer-links.json`: an
    /// address that answers with the bearer in its descriptor, and a peer that puts it in a
    /// broken answer.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_echoing_the_bearer_is_not_kept() {
        // Orbit's address answers as another server, with the bearer in its name.
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        other["label"] = json!("leaks sekrit-held");
        let (url, _) = fake_peer(vec![(200, other.to_string())], "{}").await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "sekrit-held")))
        });
        let peers = links_with_orbit(
            "orbit-echo-fail",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        let failed = peers.call(workflow_stop()).await.unwrap_err();
        assert!(failed.message.contains("<redacted>"), "{}", failed.message);
        assert!(!failed.message.contains("sekrit"), "{}", failed.message);
        let row = peers.read_row(PEER).await.unwrap().unwrap();
        assert_eq!(row.last_error, None, "a call wrote the stored link");
        let file = std::fs::read_to_string(&peers.file).unwrap();
        assert!(!file.contains("sekrit"), "{file}");

        // The peer answers in a broken shape that carries the bearer.
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|_| json!({"jsonrpc": "2.0", "id": 1, "result": {"oops": "sekrit-bearer"}})),
        )
        .await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "sekrit-bearer")))
        });
        let peers = links_with_orbit(
            "echo-broken",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() + 60_000).await;
        let failed = peers.call(workflow_stop()).await.unwrap_err();
        assert!(!failed.message.contains("sekrit"), "{}", failed.message);
        let file = std::fs::read_to_string(&peers.file).unwrap();
        assert!(!file.contains("sekrit"), "{file}");
    }

    /// The `t3_*` name a pre-rename peer needs reuses the call's way in: a held session with
    /// less than a minute left is not read again from Orbit.
    #[tokio::test(flavor = "current_thread")]
    async fn the_t3_name_reuses_the_calls_session() {
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|name| {
                if name == "t3_workflow_stop" {
                    json!({"jsonrpc": "2.0", "id": 1, "result": {
                        "content": [{"type": "text", "text": "{}"}]}})
                } else {
                    json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                        "message": format!("Tool '{name}' not found")}})
                }
            }),
        )
        .await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |_| {
            Ok((200, held_json_ending(&url, "held-1", now_ms() + 30_000)))
        });
        let peers = links_with_orbit(
            "orbit-short",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        assert_eq!(session_reads(&asked), 1);
    }

    /// A stored link without its token is no way in: when Orbit's listing fails or leaves the
    /// environment out, `/mcp`'s preflight knows nothing of it, never the link's narrow access.
    #[tokio::test(flavor = "current_thread")]
    async fn preflight_knows_nothing_of_a_tokenless_link_orbit_misses() {
        for rows in [None, Some(Vec::<Value>::new())] {
            let transport = fake_gateway(Arc::default(), Duration::ZERO, move |path| {
                assert!(is_listing(path), "{path}");
                match &rows {
                    None => Err("down".into()),
                    Some(rows) => Ok(listing(path, rows.clone(), vec![])),
                }
            });
            let peers = links_with_orbit(
                "orbit-tokenless",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, dead_url(), now_ms() + 60_000).await;
            conn_support::secret_store::remove(&peers.secrets_dir, "peer-link-test").unwrap();
            assert_eq!(McpPeers(peers).get(PEER).await.unwrap(), None);
        }
    }
}

#[cfg(test)]
#[path = "peers_delegate_tests.rs"]
mod delegate_tests;

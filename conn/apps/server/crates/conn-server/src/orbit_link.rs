//! The Hub client: how this server, as its own Node, asks the Orbit Hub
//! (`/api/v1/conn`) for the environments it may reach and for its held sessions there. It
//! serves [`PeerLinks`](crate::peers::PeerLinks) on demand: `GET /api/v1/nodes` and
//! `GET /api/v1/instances` list the host and container environments this Node may reach, and
//! `GET /api/v1/conn/environments/{id}/session` hands out this Node's held session there
//! ([`Hub::held_session`]). Its bearer stays in memory. This client never pairs: it only
//! reads.
//!
//! Orbit knows callers by their WireGuard address, so the request carries no credential. The
//! exception is a Mac VM guest, which has no WireGuard: with `ORBIT_SERVICES_URL` set, Hub
//! annotation calls go to the host's Orbit-services door with `ORBIT_MODEL_KEY` as a bearer
//! ([`services_door_transport`]). Each request goes through `crate::services::http_client`
//! (`laravel::http::client::Client`), which trusts the OS CA store natively via
//! `rustls-platform-verifier` (including Orbit's root CA) and never follows redirects
//! (`Policy::none()`).

use std::{sync::Arc, time::Duration};

use conn_hub_api::held_session::{
    self, HeldSessionFlow, HoldError, HoldTarget, Mismatch, Stage, Step,
};
use conn_source_control::Secret;
use serde_json::Value;

use crate::{
    peers::PeerLinkError,
    services::{
        annotations::MAX_SCREENSHOT_BYTES,
        http_client::{self, HttpRequest, HttpResponse, Method},
    },
};

pub const DEFAULT_HUB_URL: &str = "https://hub.orbit";
/// Overrides the Hub address, ahead of [`FORMER_HUB_VAR`].
pub const HUB_VAR: &str = "ORBIT_HUB_URL";
/// The older name of [`HUB_VAR`], still read.
pub const FORMER_HUB_VAR: &str = "ORBIT_GATEWAY_URL";
const REQUEST_TIMEOUT_SECONDS: u64 = 60;
/// The largest Hub text answer read.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Rows asked per page of a Hub list, and the most pages read of one list.
const LIST_PAGE_LIMIT: u32 = 200;
const MAX_LIST_PAGES: usize = 50;
/// The end of a held session Orbit gives without one (`"expires_at": null`): the latest time
/// a JavaScript `Date` holds, so the wire form stays valid. Such a session lasts until the
/// environment refuses it; then it is read again.
pub(crate) const NO_EXPIRY_MS: u64 = 8_640_000_000_000_000;

/// `OrbitGatewayError`: the Hub's code, or `gateway.unreachable` /
/// `gateway.response_invalid`. Never the Hub's body.
#[derive(Clone, Debug)]
pub(crate) struct HubError {
    pub(crate) code: String,
}

fn hub_error(code: &str) -> HubError {
    HubError {
        code: code.to_owned(),
    }
}

/// One environment Orbit lists: a host Node's server (`GET /api/v1/nodes`) or a container
/// Instance's (`GET /api/v1/instances`), each with a `conn` object.
#[derive(Clone, Debug)]
pub(crate) struct OrbitEnvironment {
    pub(crate) environment_id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    /// `registered`, or `session_expired` when the server must register again. The Node and
    /// Instance lists carry no session state, so their rows are `registered`.
    pub(crate) status: String,
    /// `stopped` when a container Instance sleeps; `None` for a host server.
    pub(crate) power_state: Option<String>,
    pub(crate) admin_session_expires_at: Option<String>,
}

/// This Node's held session on a Conn server (`ConnHeldSession`). The bearer never reaches a
/// log, an error or a file.
#[derive(Clone, Debug)]
pub(crate) struct HeldSession {
    pub(crate) url: String,
    pub(crate) token: Secret,
    /// When the session ends; [`NO_EXPIRY_MS`] when Orbit names no end.
    pub(crate) expires_at_ms: u64,
}

/// Why a held-session read ended without a session: the shared policy's typed end, or this
/// transport's own. It holds statuses, validated codes and Operation UUIDs, never a body, a
/// message from outside or a bearer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeldReadError {
    /// The environment id cannot name an environment (empty, too long, or with whitespace).
    Target,
    /// A request did not reach the Hub, or its answer was too large.
    Unreachable,
    /// The policy ended the read: a refusal, a failed or cancelled Operation, an identity or
    /// shape check, or the deadline.
    Hold(HoldError),
    /// The session's end has timestamp characters but is not a time this version reads.
    ExpiresAt,
}

impl HeldReadError {
    /// The read ran out of time: a caller with time left may read again.
    pub(crate) fn timed_out(&self) -> bool {
        matches!(self, Self::Hold(HoldError::TimedOut { .. }))
    }
}

/// A Hub transport: `(method, absolute API path)` to `(status, body)`, or `Err` when
/// the Hub could not be reached.
pub type Transport = Arc<
    dyn Fn(&'static str, String) -> conn_engine::BoxFuture<'static, Result<(u16, String), String>>
        + Send
        + Sync,
>;

/// `OrbitHub.request` through `laravel::http::client::Client` (trusting OS/Orbit CAs).
pub fn http_transport(hub_url: &str) -> Transport {
    let base = hub_url.trim_end_matches('/').to_owned();
    Arc::new(move |method, path| {
        let url = format!("{base}{path}");
        Box::pin(async move {
            let method = Method::from_bytes(method.as_bytes())
                .map_err(|e| format!("Invalid HTTP method: {e}"))?;
            send_json(
                method,
                url,
                None,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS),
            )
            .await
        })
    })
}

/// Whether answers from `url` may carry bearers: https, or plain http to this machine only.
pub(crate) fn protected_hub_url(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" => u.host_str().is_some_and(crate::peers::is_loopback_host),
        _ => false,
    })
}

/// The transport for held sessions: `hub_url` must be protected, requests never go
/// through `HTTP_PROXY`/`ALL_PROXY` (an answer holds a bearer), and the server trusts the
/// system CA bundle.
pub(crate) fn held_transport(hub_url: &str) -> Result<Transport, String> {
    if !protected_hub_url(hub_url) {
        return Err(format!(
            "the Orbit Hub address {hub_url} is neither https nor this machine"
        ));
    }
    let base = hub_url.trim_end_matches('/').to_owned();
    Ok(Arc::new(move |method, path| {
        let url = format!("{base}{path}");
        Box::pin(async move {
            let method = Method::from_bytes(method.as_bytes())
                .map_err(|e| format!("Invalid HTTP method: {e}"))?;
            let request = HttpRequest::new(method, url)
                .header("accept", "application/json")
                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
                .max_response_bytes(MAX_RESPONSE_BYTES)
                .no_proxy();
            let response = http_client::send(request)
                .await
                .map_err(|e| format!("Orbit is not reachable from this machine: {e}"))?;
            if response.truncated {
                return Err("Orbit answered with too much data.".to_owned());
            }
            Ok((response.status, response.text()))
        })
    }))
}

/// Sends one JSON request through `laravel::http::client::Client`, trusting the OS/Orbit CA
/// store natively and capping the response body to [`MAX_RESPONSE_BYTES`].
pub async fn send_json(
    method: Method,
    url: String,
    body: Option<String>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let mut request = HttpRequest::new(method, url)
        .header("accept", "application/json")
        .timeout(timeout)
        .max_response_bytes(MAX_RESPONSE_BYTES);
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .body(body.into_bytes());
    }
    let response = http_client::send(request)
        .await
        .map_err(|e| format!("Orbit is not reachable from this machine: {e}"))?;
    if response.truncated {
        return Err("Orbit answered with too much data.".to_owned());
    }
    Ok((response.status, response.text()))
}

/// The Hub client, as far as environment listing and held sessions need it
/// (`createOrbitGatewayClient`).
pub(crate) struct Hub {
    transport: Transport,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    pub(crate) fn new(transport: Transport) -> Self {
        Self { transport }
    }

    /// One call: the whole envelope, which holds `data`, or the Hub's error.
    async fn call_envelope(&self, method: &'static str, path: String) -> Result<Value, HubError> {
        let (status, body) = (self.transport)(method, path)
            .await
            .map_err(|_| hub_error("gateway.unreachable"))?;
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let error = &parsed["error"];
            return Err(HubError {
                code: error["code"]
                    .as_str()
                    .unwrap_or("gateway.request_failed")
                    .to_owned(),
            });
        }
        if parsed.is_object() && parsed.get("data").is_some() {
            Ok(parsed)
        } else {
            Err(hub_error("gateway.response_invalid"))
        }
    }

    /// Every row of the list at `path`, following `meta.next_cursor`.
    async fn list(&self, path: &str) -> Result<Vec<Value>, HubError> {
        let mut rows = Vec::new();
        let mut cursors = std::collections::HashSet::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_LIST_PAGES {
            let page = match &cursor {
                Some(c) => format!(
                    "{path}?limit={LIST_PAGE_LIMIT}&cursor={}",
                    conn_support::ids::encode_component(c)
                ),
                None => format!("{path}?limit={LIST_PAGE_LIMIT}"),
            };
            let mut envelope = self.call_envelope("GET", page).await?;
            let Value::Array(data) = envelope["data"].take() else {
                return Err(hub_error("gateway.response_invalid"));
            };
            rows.extend(data);
            match envelope.get("meta").and_then(|m| m.get("next_cursor")) {
                None | Some(Value::Null) => return Ok(rows),
                Some(Value::String(next)) if cursors.insert(next.clone()) => {
                    cursor = Some(next.clone());
                }
                Some(_) => return Err(hub_error("gateway.response_invalid")),
            }
        }
        Err(hub_error("gateway.response_invalid"))
    }

    /// Every environment this Node may reach: host Nodes and container Instances that run a
    /// Conn server. A row this version cannot read, or one without a server (`conn: null`), is
    /// left out, so one odd row hides only itself.
    pub(crate) async fn environments(&self) -> Result<Vec<OrbitEnvironment>, HubError> {
        let (nodes, instances) =
            tokio::try_join!(self.list("/api/v1/nodes"), self.list("/api/v1/instances"))?;
        let mut environments: Vec<OrbitEnvironment> =
            nodes.iter().filter_map(node_environment).collect();
        environments.extend(instances.iter().filter_map(instance_environment));
        Ok(environments)
    }

    /// This Node's held session on `environment_id`, read by the shared held-session policy
    /// (`conn_hub_api::held_session`). This is only its transport: each request is bounded
    /// by the time the policy gives it, each wait sleeps on the tokio clock, and the status goes
    /// to the policy as the Hub sent it. The whole read ends within `limit`, at most
    /// [`held_session::MAX_DEADLINE`]. Dropping the future cancels the request or wait in
    /// flight. It never wakes an Instance and never pairs.
    pub(crate) async fn held_session(
        &self,
        environment_id: &str,
        limit: Option<Duration>,
    ) -> Result<HeldSession, HeldReadError> {
        let now = || tokio::time::Instant::now().into_std();
        let target = HoldTarget::new(environment_id).ok_or(HeldReadError::Target)?;
        let mut flow = HeldSessionFlow::new(target, now(), limit);
        let mut step = flow.start(now());
        let held = loop {
            step = match step {
                Step::Send(request) => {
                    let sent = (self.transport)(request.method.as_str(), request.path_and_query);
                    match tokio::time::timeout(request.timeout, sent).await {
                        Ok(Ok((status, body))) => flow.on_response(now(), status, body.as_bytes()),
                        // The transport's text is not kept: it can name the address only.
                        Ok(Err(_)) => return Err(HeldReadError::Unreachable),
                        Err(_) => flow.on_timed_out(now()),
                    }
                }
                Step::Wait(wait) => {
                    tokio::time::sleep(wait).await;
                    flow.on_waited(now())
                }
                Step::Done(done) => break done.map_err(HeldReadError::Hold)?,
            };
        };
        // `None` is a session without an end; an end this version cannot read is refused.
        let expires_at_ms = match &held.expires_at {
            None => NO_EXPIRY_MS,
            Some(at) => conn_support::time::millis_from_iso(at)
                .and_then(|ms| u64::try_from(ms).ok())
                .map(|ms| ms.min(NO_EXPIRY_MS))
                .ok_or(HeldReadError::ExpiresAt)?,
        };
        Ok(HeldSession {
            url: held.url,
            token: Secret::new(held.access_token.into_inner()),
            expires_at_ms,
        })
    }
}

/// A host Node's Conn server, from a `GET /api/v1/nodes` row.
fn node_environment(row: &Value) -> Option<OrbitEnvironment> {
    let conn = row.get("conn")?.as_object()?;
    let environment_id = conn.get("environment_id")?.as_str()?.trim();
    if environment_id.is_empty() {
        return None;
    }
    let label = conn
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .or_else(|| row["name"].as_str())?;
    Some(OrbitEnvironment {
        environment_id: environment_id.to_owned(),
        label: label.to_owned(),
        url: conn.get("url")?.as_str()?.to_owned(),
        status: "registered".to_owned(),
        power_state: None,
        admin_session_expires_at: None,
    })
}

/// A container Instance's Conn server, from a `GET /api/v1/instances` row. Only active
/// Instances count; an asleep one is listed as `stopped`.
fn instance_environment(row: &Value) -> Option<OrbitEnvironment> {
    if row["status"] != "active" {
        return None;
    }
    let conn = row.get("conn")?.as_object()?;
    let environment_id = conn.get("environment_id")?.as_str()?.trim();
    if environment_id.is_empty() {
        return None;
    }
    Some(OrbitEnvironment {
        environment_id: environment_id.to_owned(),
        label: row["name"].as_str()?.to_owned(),
        url: conn.get("url")?.as_str()?.to_owned(),
        status: "registered".to_owned(),
        power_state: (row["power"] == "asleep").then(|| "stopped".to_owned()),
        admin_session_expires_at: None,
    })
}

/// A failed held-session read in words an agent can act on: only codes and our own text, never
/// the Hub's body, its message or a bearer. Every end is terminal for this read; nothing
/// here wakes an Instance or falls back to pairing.
pub(crate) fn session_failure(error: &HeldReadError, environment_id: &str) -> PeerLinkError {
    let fail = |reason, message: String| PeerLinkError::new(reason, message);
    let could_not = || {
        fail(
            "orbit",
            format!(
                "Orbit could not open a session for {environment_id}. Check that the server runs and is registered with Orbit, then try again."
            ),
        )
    };
    let unusable = || {
        fail(
            "orbit",
            format!(
                "Orbit answered with a session on {environment_id} this version cannot use. Update Conn or the Orbit Hub, then try again."
            ),
        )
    };
    let not_known = || {
        fail(
            "unknown_link",
            format!(
                "Neither a link here nor Orbit knows {environment_id}. Use conn_environment_links to list the environments this machine reaches."
            ),
        )
    };
    let hold = match error {
        HeldReadError::Target => return not_known(),
        HeldReadError::Unreachable => {
            return fail(
                "orbit",
                "The Orbit Hub did not answer. Check this machine's WireGuard link to Orbit."
                    .to_owned(),
            );
        }
        HeldReadError::ExpiresAt => return unusable(),
        HeldReadError::Hold(hold) => hold,
    };
    let known = |code: &held_session::ErrorCode| coded_failure(code.as_str(), environment_id);
    match hold {
        // 403 at either stage: this Node may not have the session, or lost access meanwhile.
        HoldError::Denied { code, .. } => known(code).unwrap_or_else(|| {
            fail(
                "node_access",
                format!(
                    "Orbit refused this machine's Node a session on {environment_id}. Check its node access in Orbit, then try again."
                ),
            )
        }),
        HoldError::NotFound {
            stage: Stage::Session,
            ..
        } => not_known(),
        HoldError::NotFound {
            stage: Stage::Operation,
            ..
        } => fail(
            "orbit",
            format!(
                "Orbit lost the Operation that opened a session on {environment_id}. Try again."
            ),
        ),
        HoldError::Conflict { code }
        | HoldError::UpstreamFailed { code }
        | HoldError::Refused { code, .. } => known(code).unwrap_or_else(could_not),
        HoldError::OperationFailed { operation_id, code } => code
            .as_ref()
            .and_then(known)
            .unwrap_or_else(|| {
                fail(
                    "orbit",
                    format!(
                        "Orbit's Operation {operation_id} could not open a session on {environment_id}. Check that the server runs and is registered with Orbit, then try again."
                    ),
                )
            }),
        HoldError::OperationCancelled { operation_id } => fail(
            "orbit",
            format!(
                "Orbit's Operation {operation_id}, which opened a session on {environment_id}, was cancelled. Try again."
            ),
        ),
        HoldError::TimedOut {
            operation_id: Some(operation_id),
        } => fail(
            "orbit",
            format!(
                "Orbit is still opening a session on {environment_id} (Operation {operation_id}). Try again in a minute."
            ),
        ),
        HoldError::TimedOut { operation_id: None } => fail(
            "orbit",
            format!(
                "Orbit did not hand out a session on {environment_id} in time. Try again in a minute."
            ),
        ),
        HoldError::Mismatch {
            field: Mismatch::EnvironmentId,
        } => fail(
            "orbit",
            format!(
                "Orbit answered with a session for another environment than {environment_id}. It was not used."
            ),
        ),
        HoldError::Mismatch { .. }
        | HoldError::Malformed { .. }
        | HoldError::UnexpectedStatus { .. }
        | HoldError::OutOfOrder => unusable(),
    }
}

/// Our words for a Hub code we know. An unknown code is text from outside: it is never
/// shown, so this gives `None` for it.
fn coded_failure(code: &str, environment_id: &str) -> Option<PeerLinkError> {
    let fail = |reason, message: String| Some(PeerLinkError::new(reason, message));
    match code {
        "peer.identity_unknown" | "node_access.required" => fail(
            "node_access",
            format!(
                "This machine's Orbit Node has no node access to the Node that serves {environment_id}. Give it node access in Orbit, then try again."
            ),
        ),
        "conn.environment_asleep" => fail(
            "orbit",
            format!(
                "The Orbit Instance that serves {environment_id} is asleep, and this Node holds no session there. Wake the Instance, then try again."
            ),
        ),
        "conn.session_expired" | "conn.admin_session_expired" => fail(
            "orbit",
            format!(
                "Orbit's admin session on {environment_id} expired. That server renews it when it registers with Orbit again (on its next start); try again after that."
            ),
        ),
        "conn.environment_unavailable" => fail(
            "orbit",
            format!(
                "The Orbit Instance that serves {environment_id} is not available now (it may be starting, stopping or being removed). Try again later."
            ),
        ),
        "conn.environment_not_instance" => fail(
            "orbit",
            format!(
                "The Orbit Hub hands out sessions only for container Instances, and {environment_id} is a host server. Update the Orbit Hub, then try again."
            ),
        ),
        "instance.removal_conflict" => fail(
            "orbit",
            format!("Orbit is removing the Instance that serves {environment_id}."),
        ),
        code if code == "resource.not_found" || code.ends_with(".not_found") => fail(
            "unknown_link",
            format!(
                "Neither a link here nor Orbit knows {environment_id}. Use conn_environment_links to list the environments this machine reaches."
            ),
        ),
        _ => None,
    }
}

/// The Orbit Hub as this server's [`PeerLinks`](crate::peers::PeerLinks) uses it.
#[derive(Debug)]
pub struct OrbitAccess {
    pub(crate) hub: Hub,
    /// Orbit is known to serve this server from the start: `ORBIT_HUB_URL` or
    /// `ORBIT_GATEWAY_URL`, or a test. Otherwise Orbit counts once it has registered this server
    /// ([`crate::auth::AuthStore::orbit_registered`]).
    pub(crate) configured: bool,
}

impl OrbitAccess {
    /// Orbit through `transport`, on from the start.
    pub fn with_transport(transport: Transport) -> Self {
        Self {
            hub: Hub::new(transport),
            configured: true,
        }
    }

    /// The Hub of this server: the override, else [`DEFAULT_HUB_URL`]. Each must be https (plain
    /// http only to this machine). Requests trust the system CA bundle; there is no custom CA
    /// file or flag.
    pub fn for_server() -> Result<Self, String> {
        Self::at(configured_hub())
    }

    /// The Hub at `configured`, else [`DEFAULT_HUB_URL`].
    fn at(configured: Option<String>) -> Result<Self, String> {
        let url = configured
            .clone()
            .unwrap_or_else(|| DEFAULT_HUB_URL.to_owned());
        Ok(Self {
            hub: Hub::new(held_transport(&url)?),
            configured: configured.is_some(),
        })
    }
}

/// `value` without a trailing slash, if it is an http(s) URL.
fn url_of(value: Option<&str>) -> Option<String> {
    let value = value?.trim().trim_end_matches('/');
    (value.starts_with("https://") || value.starts_with("http://")).then(|| value.to_owned())
}

/// The first of `candidates` that is an address: [`HUB_VAR`], then [`FORMER_HUB_VAR`].
fn pick_configured(candidates: [Option<&str>; 2]) -> Option<String> {
    candidates.into_iter().find_map(url_of)
}

/// The Hub address set for this server, by [`HUB_VAR`] or [`FORMER_HUB_VAR`]; `None` when neither
/// names one.
pub(crate) fn configured_hub() -> Option<String> {
    let [hub, former] = [HUB_VAR, FORMER_HUB_VAR].map(|name| std::env::var(name).ok());
    pick_configured([hub.as_deref(), former.as_deref()])
}

/// One Hub request with an optional JSON body or binary upload and `Idempotency-Key`: a
/// body-bearing call the annotation routes need ([`HubAnnotationClient`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubRequest {
    accept: &'static str,
    max_response_bytes: usize,
    pub method: &'static str,
    /// The absolute API path with its query.
    pub path: String,
    /// A JSON body.
    pub body: Option<String>,
    /// Binary bytes with their own `Content-Type`, instead of a JSON body.
    pub upload: Option<HubUpload>,
    pub idempotency_key: Option<String>,
}

/// A binary upload or download: a screenshot's bytes and its image type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HubUpload {
    /// `image/png`, `image/jpeg` or `image/webp`.
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
}

/// A Hub transport returning the raw HTTP response, or `Err` when the
/// Hub could not be reached.
pub type HubTransport = Arc<
    dyn Fn(HubRequest) -> conn_engine::BoxFuture<'static, Result<HttpResponse, String>>
        + Send
        + Sync,
>;

/// Sends Hub annotation calls to the host's Orbit-services door instead of the Hub. A Mac
/// VM guest has no WireGuard, so the host forwards its calls to the Hub.
pub const SERVICES_URL_VAR: &str = "ORBIT_SERVICES_URL";
/// The Instance credential the services door checks, sent as `Authorization: Bearer`.
pub const MODEL_KEY_VAR: &str = "ORBIT_MODEL_KEY";

/// The variables that carry the Instance credential to the agents, as its host writes them with
/// model forwarding on (`crates/ai-forwarder/src/http.rs` at the repository root).
const CREDENTIAL_VARS: [&str; 3] = [MODEL_KEY_VAR, "ANTHROPIC_AUTH_TOKEN", "ROUTER_TOKEN"];

/// The credentials this server's agents inherit from it, for
/// [`conn_engine::EngineConfig::inherited_credentials`].
pub(crate) fn inherited_credentials(read: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let read = |name: &&str| Some(read(name)?.trim().to_owned());
    let mut values: Vec<String> = CREDENTIAL_VARS.iter().filter_map(read).collect();
    values.sort();
    values.dedup();
    values
}

/// How the device tools reach Macs: through this Instance's services door, with its own
/// credential. `None` outside a Linux Instance, where agents get no device tools: a Mac's door
/// serves no device route to its VMs.
pub(crate) fn mac_access() -> Option<conn_devices::MacAccess> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let door = std::env::var_os(SERVICES_URL_VAR)?;
    let key = std::env::var(MODEL_KEY_VAR).ok();
    // Read at start: an update replaces the file, and the path then names the new one.
    let access = std::env::current_exe()
        .map_err(|_| "this server's executable has no path".to_owned())
        .and_then(|program| device_door(&door.to_string_lossy(), key.as_deref(), program));
    access
        .inspect_err(|error| eprintln!("conn-server: agents get no device tools: {error}"))
        .ok()
}

fn device_door(
    services_url: &str,
    model_key: Option<&str>,
    program: std::path::PathBuf,
) -> Result<conn_devices::MacAccess, String> {
    Ok(conn_devices::MacAccess {
        door: services_door_base(services_url)?,
        credential: services_key(model_key)?.expose().to_owned(),
        program,
    })
}

fn services_key(model_key: Option<&str>) -> Result<Secret, String> {
    model_key.and_then(Secret::non_empty).ok_or_else(|| {
        format!("{SERVICES_URL_VAR} is set, but {MODEL_KEY_VAR} is missing or empty")
    })
}

/// Sends one prepared request: [`http_client::send`], or a fake in tests.
type HttpSend = Arc<
    dyn Fn(
            HttpRequest,
        ) -> conn_engine::BoxFuture<
            'static,
            Result<http_client::HttpResponse, http_client::HttpError>,
        > + Send
        + Sync,
>;

fn http_send() -> HttpSend {
    Arc::new(|request| Box::pin(http_client::send(request)))
}

/// The transport for Hub annotation calls. Orbit knows this machine by its WireGuard address,
/// which is the call's authentication: `hub_url` must be protected (https, or plain http
/// to this machine) and requests never go through `HTTP_PROXY`/`ALL_PROXY`, which would hide
/// that address. The response body is bounded.
pub(crate) fn hub_transport(hub_url: &str) -> Result<HubTransport, String> {
    if !protected_hub_url(hub_url) {
        return Err(format!(
            "the Orbit Hub address {hub_url} is neither https nor this machine"
        ));
    }
    let base = hub_url.trim_end_matches('/').to_owned();
    Ok(hub_http_transport(base, None, http_send()))
}

/// The base of the services door at `services_url`: plain http to a private IPv4 address
/// (`10/8`, `172.16/12`, `192.168/16`), with no credentials, path, query or fragment. The
/// error never repeats the value.
fn services_door_base(services_url: &str) -> Result<String, String> {
    let refused =
        || format!("{SERVICES_URL_VAR} must be plain http to a private IPv4 address, with no path");
    let url = url::Url::parse(services_url.trim()).map_err(|_| refused())?;
    let bare = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.path(), "" | "/");
    if url.scheme() != "http" || !bare {
        return Err(refused());
    }
    let Some(url::Host::Ipv4(ip)) = url.host() else {
        return Err(refused());
    };
    if !ip.is_private() {
        return Err(refused());
    }
    let port = url.port_or_known_default().unwrap_or(80);
    Ok(format!("http://{ip}:{port}"))
}

/// The transport for Hub annotation calls through the services door at `services_url`, with
/// `model_key` as the bearer. It fails closed: a bad address or a missing key is an error,
/// never the Hub. Like [`hub_transport`] it bypasses the proxy and bounds the answer.
pub(crate) fn services_door_transport(
    services_url: &str,
    model_key: Option<&str>,
) -> Result<HubTransport, String> {
    services_door_transport_with(services_url, model_key, http_send())
}

fn services_door_transport_with(
    services_url: &str,
    model_key: Option<&str>,
    send: HttpSend,
) -> Result<HubTransport, String> {
    let base = services_door_base(services_url)?;
    let key = services_key(model_key)?;
    Ok(hub_http_transport(base, Some(key), send))
}

/// The Hub transport to `base`: JSON or upload bodies, `Idempotency-Key`, `bearer` as
/// `Authorization` when set, no proxy and a bounded answer.
fn hub_http_transport(base: String, bearer: Option<Secret>, send: HttpSend) -> HubTransport {
    Arc::new(move |request: HubRequest| {
        let http = hub_http_request(&base, bearer.as_ref(), request);
        let send = send.clone();
        Box::pin(async move {
            send(http?)
                .await
                .map_err(|e| format!("Orbit is not reachable from this machine: {e}"))
        })
    })
}

fn hub_http_request(
    base: &str,
    bearer: Option<&Secret>,
    request: HubRequest,
) -> Result<HttpRequest, String> {
    let url = format!("{base}{}", request.path);
    let method = Method::from_bytes(request.method.as_bytes())
        .map_err(|e| format!("Invalid HTTP method: {e}"))?;
    let mut http = HttpRequest::new(method, url)
        .header("accept", request.accept)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
        .max_response_bytes(request.max_response_bytes)
        .no_proxy();
    if let Some(bearer) = bearer {
        http = http.secret_header("authorization", "Bearer ", bearer.clone());
    }
    if let Some(key) = request.idempotency_key {
        http = http.header("idempotency-key", key);
    }
    if let Some(body) = request.body {
        http = http
            .header("content-type", "application/json")
            .body(body.into_bytes());
    } else if let Some(upload) = request.upload {
        http = http
            .header("content-type", upload.content_type)
            .body(upload.bytes);
    }
    Ok(http)
}

/// Why a Hub annotation call failed. It keeps the status, the Hub's code and its
/// `details`, never the message.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum HubCallError {
    /// The request did not reach the Hub, or its answer was too large.
    Unreachable,
    /// A non-2xx answer.
    Refused {
        status: u16,
        code: String,
        details: Value,
    },
    /// A 2xx answer without the expected data or image type.
    Invalid,
}

trait HubReply: Sized {
    const ACCEPT: &'static str;
    const LIMIT: usize;
    fn decode(response: HttpResponse) -> Result<Self, HubCallError>;
}

impl HubReply for Value {
    const ACCEPT: &'static str = "application/json";
    const LIMIT: usize = MAX_RESPONSE_BYTES;

    fn decode(response: HttpResponse) -> Result<Self, HubCallError> {
        let status = response.status;
        let mut parsed: Value = serde_json::from_str(&response.text()).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            // `get`, never `IndexMut`: an answer that is an array or a string must not panic.
            let error = parsed.get("error");
            return Err(HubCallError::Refused {
                status,
                code: error
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("gateway.request_failed")
                    .to_owned(),
                details: error
                    .and_then(|e| e.get("details"))
                    .cloned()
                    .unwrap_or(Value::Null),
            });
        }
        match parsed.get_mut("data") {
            Some(data) => Ok(data.take()),
            None => Err(HubCallError::Invalid),
        }
    }
}

impl HubReply for HubUpload {
    const ACCEPT: &'static str = "image/png, image/jpeg, image/webp";
    const LIMIT: usize = MAX_SCREENSHOT_BYTES;

    fn decode(response: HttpResponse) -> Result<Self, HubCallError> {
        if !(200..300).contains(&response.status) {
            // A binary reply is opaque even on failure. Never copy it into error details.
            return Err(HubCallError::Refused {
                status: response.status,
                code: "gateway.request_failed".into(),
                details: Value::Null,
            });
        }
        let media_type = response
            .header("content-type")
            .and_then(|value| value.split(';').next())
            .ok_or(HubCallError::Invalid)?
            .trim();
        let content_type = ["image/png", "image/jpeg", "image/webp"]
            .into_iter()
            .find(|ty| ty.eq_ignore_ascii_case(media_type))
            .ok_or(HubCallError::Invalid)?;
        Ok(Self {
            content_type,
            bytes: response.body,
        })
    }
}

/// What a Hub annotation call sends besides its method and path.
#[derive(Clone, Debug, Default)]
struct Sent {
    body: Option<Value>,
    upload: Option<HubUpload>,
    idempotency_key: Option<String>,
}

impl Sent {
    fn json(body: serde_json::Map<String, Value>) -> Self {
        Self {
            body: Some(Value::Object(body)),
            ..Self::default()
        }
    }
}

/// An annotation's owner thread, as every Hub annotation call names it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HubOwner<'a> {
    pub(crate) environment_id: &'a str,
    pub(crate) thread_id: &'a str,
}

impl HubOwner<'_> {
    fn query(&self) -> String {
        format!(
            "environment_id={}&thread_id={}",
            conn_support::ids::encode_component(self.environment_id),
            conn_support::ids::encode_component(self.thread_id)
        )
    }

    fn body(&self) -> serde_json::Map<String, Value> {
        let mut body = serde_json::Map::new();
        body.insert("environment_id".into(), self.environment_id.into());
        body.insert("thread_id".into(), self.thread_id.into());
        body
    }
}

/// `task:preview` and `task:preview:image`: the UI evidence of this Instance's own task. The services door vouches for the
/// Instance and the Hub answers for no other task. Why a read failed stays here.
impl conn_mcp::TaskPreviewsPort for HubAnnotationClient {
    fn revision(&self, id: u64, sha: &str, nr: u64) -> conn_engine::BoxFuture<'_, Option<Value>> {
        let sent = Sent::default();
        let found = self.call(
            "GET",
            format!("/api/v1/tasks/{id}/previews/{sha}/{nr}"),
            sent,
        );
        Box::pin(async move { found.await.ok() })
    }

    fn image(
        &self,
        id: u64,
        sha: &str,
        nr: u64,
        image: u64,
    ) -> conn_engine::BoxFuture<'_, Option<Vec<u8>>> {
        let sent = Sent::default();
        let png = self.call(
            "GET",
            format!("/api/v1/tasks/{id}/previews/{sha}/{nr}/images/{image}"),
            sent,
        );
        Box::pin(async move {
            let png: HubUpload = png.await.ok()?;
            (png.content_type == "image/png").then_some(png.bytes)
        })
    }
}

/// The Hub's HTTP annotation routes (`/api/v1/annotations`), as Conn Server calls them for the
/// Orbit Project its Instance serves: intake, list, claim, complete, release, update (PATCH),
/// reassign, screenshot upload and download, and delete.
#[derive(Clone)]
pub struct HubAnnotationClient {
    transport: HubTransport,
}

impl std::fmt::Debug for HubAnnotationClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubAnnotationClient")
            .finish_non_exhaustive()
    }
}

impl HubAnnotationClient {
    pub(crate) fn new(transport: HubTransport) -> Self {
        Self { transport }
    }

    /// The client for this server. With [`SERVICES_URL_VAR`] set, every call goes
    /// through that services door with [`MODEL_KEY_VAR`] as its bearer, and a bad door is an
    /// error, never the Hub. Otherwise the configured Hub, else
    /// [`DEFAULT_HUB_URL`].
    pub(crate) fn for_server() -> Result<Self, String> {
        // A value that is not UTF-8 counts as set and invalid, so it never means "unset".
        let services_url =
            std::env::var_os(SERVICES_URL_VAR).map(|url| url.into_string().unwrap_or_default());
        let model_key = std::env::var(MODEL_KEY_VAR).ok();
        let transport = match services_url {
            Some(url) => services_door_transport(&url, model_key.as_deref())?,
            None => hub_transport(&configured_hub().unwrap_or_else(|| DEFAULT_HUB_URL.to_owned()))?,
        };
        Ok(Self::new(transport))
    }

    /// The expected reply determines the read limit before the request leaves.
    async fn call<R: HubReply>(
        &self,
        method: &'static str,
        path: String,
        sent: Sent,
    ) -> Result<R, HubCallError> {
        let request = HubRequest {
            accept: R::ACCEPT,
            max_response_bytes: R::LIMIT,
            method,
            path,
            body: sent.body.map(|body| body.to_string()),
            upload: sent.upload,
            idempotency_key: sent.idempotency_key,
        };
        let response = (self.transport)(request)
            .await
            .map_err(|_| HubCallError::Unreachable)?;
        if response.truncated || response.body.len() > R::LIMIT {
            return Err(HubCallError::Unreachable);
        }
        R::decode(response)
    }

    /// `annotation:create`: the intake `body` under `idempotency_key`. A replay answers the
    /// stored annotation.
    pub(crate) async fn intake(&self, body: Value, key: &str) -> Result<Value, HubCallError> {
        let sent = Sent {
            body: Some(body),
            upload: None,
            idempotency_key: Some(key.to_owned()),
        };
        self.call("POST", "/api/v1/annotations".to_owned(), sent)
            .await
    }

    /// `annotation:list`: every annotation `owner` holds in `project_id`.
    pub(crate) async fn list(
        &self,
        owner: HubOwner<'_>,
        project_id: i64,
    ) -> Result<Vec<Value>, HubCallError> {
        self.list_query(format!("{}&project_id={project_id}", owner.query()))
            .await
    }

    /// Deliveries name the owner, which may hold annotations in several Projects.
    pub(crate) async fn list_owner(&self, owner: HubOwner<'_>) -> Result<Vec<Value>, HubCallError> {
        self.list_query(owner.query()).await
    }

    async fn list_query(&self, query: String) -> Result<Vec<Value>, HubCallError> {
        let sent = Sent::default();
        let listed = self.call("GET", format!("/api/v1/annotations?{query}"), sent);
        match listed.await? {
            Value::Array(rows) => Ok(rows),
            _ => Err(HubCallError::Invalid),
        }
    }

    /// `annotation:claim`: `claimant` (the owner without one) claims `id`.
    pub(crate) async fn claim(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        claimant: Option<&str>,
    ) -> Result<Value, HubCallError> {
        let mut body = owner.body();
        if let Some(claimant) = claimant {
            body.insert("claimant_thread_id".into(), claimant.into());
        }
        let sent = Sent::json(body);
        self.call("POST", format!("/api/v1/annotations/{id}/claim"), sent)
            .await
    }

    /// `annotation:complete`: finishes the claim `claimant` holds, or any claim without one.
    pub(crate) async fn complete(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        claimant: Option<&str>,
        summary: Option<&str>,
    ) -> Result<Value, HubCallError> {
        let mut body = owner.body();
        if let Some(claimant) = claimant {
            body.insert("claimant_thread_id".into(), claimant.into());
        }
        if let Some(summary) = summary {
            body.insert("summary".into(), summary.into());
        }
        let sent = Sent::json(body);
        self.call("POST", format!("/api/v1/annotations/{id}/complete"), sent)
            .await
    }

    /// `annotation:release`: back to `todo`; a question carries its text as `summary`.
    pub(crate) async fn release(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        claimant: Option<&str>,
        summary: Option<&str>,
        question: bool,
    ) -> Result<Value, HubCallError> {
        let mut body = owner.body();
        if let Some(claimant) = claimant {
            body.insert("claimant_thread_id".into(), claimant.into());
        }
        if let Some(summary) = summary {
            body.insert("summary".into(), summary.into());
        }
        if question {
            body.insert("question".into(), true.into());
        }
        let sent = Sent::json(body);
        self.call("POST", format!("/api/v1/annotations/{id}/release"), sent)
            .await
    }

    /// `annotation:update`: the new comment, fenced on `expected_revision`.
    pub(crate) async fn update(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        expected_revision: i64,
        comment: &str,
    ) -> Result<Value, HubCallError> {
        let mut body = owner.body();
        body.insert("expected_revision".into(), expected_revision.into());
        body.insert("comment".into(), comment.into());
        let sent = Sent::json(body);
        self.call("PATCH", format!("/api/v1/annotations/{id}"), sent)
            .await
    }

    /// `annotation:reassign`: hands `id` to the owner `to`, fenced on `expected_revision`.
    pub(crate) async fn reassign(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        expected_revision: i64,
        to: HubOwner<'_>,
    ) -> Result<Value, HubCallError> {
        let mut body = owner.body();
        body.insert("expected_revision".into(), expected_revision.into());
        body.insert("to".into(), Value::Object(to.body()));
        let sent = Sent::json(body);
        self.call("POST", format!("/api/v1/annotations/{id}/reassign"), sent)
            .await
    }

    /// `annotation:screenshot:upload`: the one screenshot of `id`, which `owner` holds. The
    /// same bytes again (the same SHA-256) replay the stored screenshot; other bytes are a
    /// `409` conflict, never a replacement. Answers the screenshot's metadata.
    pub(crate) async fn upload_screenshot(
        &self,
        id: i64,
        owner: HubOwner<'_>,
        upload: HubUpload,
    ) -> Result<Value, HubCallError> {
        let query = owner.query();
        let sent = Sent {
            upload: Some(upload),
            ..Sent::default()
        };
        // One line: the Hub caller scan (`contracts/hub-inventory`) reads each line.
        #[rustfmt::skip]
        let put = self.call("PUT", format!("/api/v1/annotations/{id}/screenshot?{query}"), sent);
        put.await
    }

    /// Downloads the screenshot held by the annotation's owner thread.
    pub(crate) async fn download_screenshot(
        &self,
        id: i64,
        owner: HubOwner<'_>,
    ) -> Result<HubUpload, HubCallError> {
        let query = owner.query();
        let sent = Sent::default();
        // Keep the method and path together for the Hub caller scan.
        #[rustfmt::skip]
        let get = self.call("GET", format!("/api/v1/annotations/{id}/screenshot?{query}"), sent);
        get.await
    }

    /// `annotation:delete`: `true` when this call removed it, `false` when it was gone.
    pub(crate) async fn delete(&self, id: i64, owner: HubOwner<'_>) -> Result<bool, HubCallError> {
        let query = owner.query();
        let sent = Sent::default();
        let removed = self.call("DELETE", format!("/api/v1/annotations/{id}?{query}"), sent);
        let data: Value = removed.await?;
        data["removed"].as_bool().ok_or(HubCallError::Invalid)
    }
}

#[cfg(test)]
pub(crate) fn json_reply((status, body): (u16, Value)) -> HttpResponse {
    HttpResponse {
        status,
        headers: Vec::new(),
        body: body.to_string().into_bytes(),
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A Hub that records each body-bearing request and answers from `answer`.
    fn hub_client(
        answer: impl Fn(&HubRequest) -> (u16, Value) + Send + Sync + 'static,
    ) -> (HubAnnotationClient, Arc<std::sync::Mutex<Vec<HubRequest>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let transport: HubTransport = Arc::new(move |request: HubRequest| {
            let reply = answer(&request);
            log.lock().unwrap().push(request);
            Box::pin(async move { Ok(json_reply(reply)) })
        });
        (HubAnnotationClient::new(transport), seen)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orbit_link_hub_annotation_routes_send_their_method_path_body_and_key() {
        let (client, seen) = hub_client(|request| match request.method {
            "DELETE" => (200, json!({"data": {"removed": true}})),
            "GET" => (200, json!({"data": [], "meta": {}})),
            _ => (200, json!({"data": {"id": 1}})),
        });
        let owner = HubOwner {
            environment_id: "env 1",
            thread_id: "thread/1",
        };
        let to = HubOwner {
            environment_id: "env 1",
            thread_id: "thread-2",
        };
        client.intake(json!({"a": 1}), "key-1").await.unwrap();
        assert_eq!(client.list(owner, 7).await.unwrap(), Vec::<Value>::new());
        client.claim(3, owner, Some("sub")).await.unwrap();
        client.complete(3, owner, None, Some("done")).await.unwrap();
        client
            .release(3, owner, Some("sub"), Some("why?"), true)
            .await
            .unwrap();
        client.update(3, owner, 4, "edited").await.unwrap();
        client.reassign(3, owner, 5, to).await.unwrap();
        assert!(client.delete(3, owner).await.unwrap());

        let seen = seen.lock().unwrap().clone();
        let sent: Vec<(&str, &str, Option<Value>, Option<&str>)> = seen
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    r.body.as_deref().map(|b| serde_json::from_str(b).unwrap()),
                    r.idempotency_key.as_deref(),
                )
            })
            .collect();
        let owned = |extra: Value| {
            let mut body = json!({"environment_id": "env 1", "thread_id": "thread/1"});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            Some(body)
        };
        let query = "environment_id=env%201&thread_id=thread%2F1";
        assert_eq!(
            sent,
            vec![
                (
                    "POST",
                    "/api/v1/annotations",
                    Some(json!({"a": 1})),
                    Some("key-1")
                ),
                (
                    "GET",
                    &*format!("/api/v1/annotations?{query}&project_id=7"),
                    None,
                    None
                ),
                (
                    "POST",
                    "/api/v1/annotations/3/claim",
                    owned(json!({"claimant_thread_id": "sub"})),
                    None
                ),
                (
                    "POST",
                    "/api/v1/annotations/3/complete",
                    owned(json!({"summary": "done"})),
                    None
                ),
                (
                    "POST",
                    "/api/v1/annotations/3/release",
                    owned(
                        json!({"claimant_thread_id": "sub", "summary": "why?", "question": true})
                    ),
                    None
                ),
                (
                    "PATCH",
                    "/api/v1/annotations/3",
                    owned(json!({"expected_revision": 4, "comment": "edited"})),
                    None
                ),
                (
                    "POST",
                    "/api/v1/annotations/3/reassign",
                    owned(json!({"expected_revision": 5,
                        "to": {"environment_id": "env 1", "thread_id": "thread-2"}})),
                    None
                ),
                (
                    "DELETE",
                    &*format!("/api/v1/annotations/3?{query}"),
                    None,
                    None
                ),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orbit_link_hub_screenshot_upload_puts_the_bytes_with_their_image_type() {
        let (client, seen) = hub_client(|request| match request.upload {
            Some(_) => (201, json!({"data": {"sha256": "ab", "mime": "image/png"}})),
            None => (400, json!({"error": {"code": "validation_failed"}})),
        });
        let owner = HubOwner {
            environment_id: "env 1",
            thread_id: "thread/1",
        };
        for content_type in ["image/png", "image/jpeg", "image/webp"] {
            let upload = HubUpload {
                content_type,
                bytes: vec![0, 159, 146, 150, 255],
            };
            let answer = client.upload_screenshot(3, owner, upload).await.unwrap();
            assert_eq!(answer["sha256"], "ab");
        }
        let seen = seen.lock().unwrap().clone();
        let sent: Vec<_> = seen
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    r.body.clone(),
                    r.idempotency_key.clone(),
                    r.upload.as_ref().map(|u| (u.content_type, u.bytes.clone())),
                )
            })
            .collect();
        let path = "/api/v1/annotations/3/screenshot?environment_id=env%201&thread_id=thread%2F1";
        let bytes = vec![0, 159, 146, 150, 255];
        assert_eq!(
            sent,
            vec![
                ("PUT", path, None, None, Some(("image/png", bytes.clone()))),
                ("PUT", path, None, None, Some(("image/jpeg", bytes.clone()))),
                ("PUT", path, None, None, Some(("image/webp", bytes))),
            ]
        );

        // A conflict keeps its status and code: another screenshot is never replaced.
        let (client, _) = hub_client(|_| {
            (
                409,
                json!({"error": {"code": "annotation_asset.conflict", "message": "m"}}),
            )
        });
        let upload = HubUpload {
            content_type: "image/png",
            bytes: vec![1],
        };
        assert_eq!(
            client
                .upload_screenshot(3, owner, upload)
                .await
                .unwrap_err(),
            HubCallError::Refused {
                status: 409,
                code: "annotation_asset.conflict".into(),
                details: Value::Null,
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn orbit_link_hub_annotation_refusals_keep_status_code_and_details_only() {
        let (client, _) = hub_client(|_| {
            (
                409,
                json!({"error": {"code": "annotation.not_claimable", "message": "secret text",
                    "details": {"status": "done"}}}),
            )
        });
        let owner = HubOwner {
            environment_id: "e",
            thread_id: "t",
        };
        assert_eq!(
            client.claim(1, owner, None).await.unwrap_err(),
            HubCallError::Refused {
                status: 409,
                code: "annotation.not_claimable".into(),
                details: json!({"status": "done"}),
            }
        );
        // An answer that is not an object never panics: an array refusal and an array success.
        let (client, _) = hub_client(|_| (500, json!(["not", "an", "object"])));
        assert_eq!(
            client.claim(1, owner, None).await.unwrap_err(),
            HubCallError::Refused {
                status: 500,
                code: "gateway.request_failed".into(),
                details: Value::Null,
            }
        );
        let (client, _) = hub_client(|_| (200, json!(["x"])));
        assert_eq!(
            client.claim(1, owner, None).await.unwrap_err(),
            HubCallError::Invalid
        );
        let (client, _) = hub_client(|_| (200, json!({"nope": true})));
        assert_eq!(
            client.update(1, owner, 1, "x").await.unwrap_err(),
            HubCallError::Invalid
        );
        let unreachable: HubTransport = Arc::new(|_| Box::pin(async { Err("down".to_owned()) }));
        let client = HubAnnotationClient::new(unreachable);
        assert_eq!(
            client.delete(1, owner).await.unwrap_err(),
            HubCallError::Unreachable
        );
    }

    #[test]
    fn orbit_link_hub_annotation_transport_needs_a_protected_hub() {
        assert!(hub_transport("https://hub.orbit").is_ok());
        assert!(hub_transport("http://127.0.0.1:8080").is_ok());
        assert!(hub_transport("http://hub.orbit").is_err());
    }

    const DOOR: &str = "http://192.168.64.1:8319";
    const DOOR_KEY: &str = "orbit-model-key-marker-7f3a";

    type SentLog = Arc<std::sync::Mutex<Vec<HttpRequest>>>;

    /// A sender that records each prepared request and answers from `answer`, never the network.
    fn recording_send(
        answer: impl Fn(&HttpRequest) -> Result<HttpResponse, http_client::HttpError>
        + Send
        + Sync
        + 'static,
    ) -> (HttpSend, SentLog) {
        let seen: SentLog = Arc::default();
        let log = seen.clone();
        let send: HttpSend = Arc::new(move |request: HttpRequest| {
            let reply = answer(&request);
            log.lock().unwrap().push(request);
            Box::pin(async move { reply })
        });
        (send, seen)
    }

    fn ok_data(_: &HttpRequest) -> Result<HttpResponse, http_client::HttpError> {
        Ok(json_reply((200, json!({ "data": [] }))))
    }

    /// Each header as `name: value`, the bearer's value included (only the test sees it).
    fn header_lines(request: &HttpRequest) -> Vec<String> {
        request
            .headers
            .iter()
            .map(|(name, value)| match value {
                http_client::HeaderText::Plain(text) => format!("{name}: {text}"),
                http_client::HeaderText::Secret { prefix, secret } => {
                    format!("{name}: {prefix}{}", secret.expose())
                }
            })
            .collect()
    }

    const OWNER: HubOwner<'static> = HubOwner {
        environment_id: "env-1",
        thread_id: "thread-1",
    };

    // Model the HTTP reader's cap, including the flag set on the first excess byte.
    fn screenshot_send(
        status: u16,
        content_type: Option<&'static str>,
        bytes: Vec<u8>,
    ) -> (HttpSend, SentLog) {
        recording_send(move |request| {
            let limit = request.max_response_bytes;
            Ok(HttpResponse {
                status,
                headers: content_type
                    .into_iter()
                    .map(|ty| ("content-type".into(), ty.into()))
                    .collect(),
                body: bytes.iter().take(limit).copied().collect(),
                truncated: bytes.len() > limit,
            })
        })
    }

    fn direct_client(send: HttpSend) -> HubAnnotationClient {
        HubAnnotationClient::new(hub_http_transport(DEFAULT_HUB_URL.to_owned(), None, send))
    }

    #[tokio::test]
    async fn screenshot_download_returns_bytes_and_type() {
        let owner = HubOwner {
            environment_id: "env 1",
            thread_id: "thread/1",
        };
        for ty in ["image/png", "image/jpeg", "image/webp"] {
            let bytes = vec![0xff, 0, 0x80, 42];
            let (send, seen) = screenshot_send(200, Some(ty), bytes.clone());
            let image = direct_client(send)
                .download_screenshot(3, owner)
                .await
                .unwrap();
            assert_eq!(image.bytes, bytes);
            assert_eq!(image.content_type, ty);
            let seen = seen.lock().unwrap();
            let request = &seen[0];
            assert_eq!(request.method, Method::GET);
            assert_eq!(
                request.url,
                "https://hub.orbit/api/v1/annotations/3/screenshot?environment_id=env%201&thread_id=thread%2F1"
            );
            assert!(request.body.is_none());
            assert_eq!(
                header_lines(request),
                ["accept: image/png, image/jpeg, image/webp"]
            );
        }
    }

    #[tokio::test]
    async fn screenshot_download_accepts_exactly_8_mib() {
        let size = 8 * 1024 * 1024;
        let (send, seen) = screenshot_send(200, Some("image/png"), vec![0xff; size]);
        let image = direct_client(send)
            .download_screenshot(1, OWNER)
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap()[0].max_response_bytes, size);
        assert_eq!(image.bytes.len(), size);
    }

    #[tokio::test]
    async fn screenshot_download_refuses_8_mib_plus_one() {
        let (send, _) = screenshot_send(200, Some("image/png"), vec![0xff; 8 * 1024 * 1024 + 1]);
        let result = direct_client(send).download_screenshot(1, OWNER).await;
        assert!(matches!(result, Err(HubCallError::Unreachable)));
    }

    #[tokio::test]
    async fn screenshot_download_refuses_other_content_types() {
        for ty in [
            None,
            Some("text/plain"),
            Some("image/gif"),
            Some("image/pngx"),
        ] {
            let (send, _) = screenshot_send(200, ty, b"private".to_vec());
            assert_eq!(
                direct_client(send).download_screenshot(1, OWNER).await,
                Err(HubCallError::Invalid)
            );
        }
    }

    #[tokio::test]
    async fn screenshot_download_omits_error_body() {
        let body = br#"{"error":{"code":"private","details":"private"}}"#;
        let (send, _) = screenshot_send(403, Some("application/json"), body.to_vec());
        assert_eq!(
            direct_client(send).download_screenshot(1, OWNER).await,
            Err(HubCallError::Refused {
                status: 403,
                code: "gateway.request_failed".into(),
                details: Value::Null,
            })
        );
    }

    #[tokio::test]
    async fn screenshot_download_uses_the_services_door_when_set() {
        let (send, seen) = screenshot_send(200, Some("image/webp"), vec![0xff]);
        let transport = services_door_transport_with(DOOR, Some(DOOR_KEY), send).unwrap();
        let image = HubAnnotationClient::new(transport)
            .download_screenshot(1, OWNER)
            .await
            .unwrap();
        assert_eq!(image.bytes, [0xff]);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].url,
            format!(
                "{DOOR}/api/v1/annotations/1/screenshot?environment_id=env-1&thread_id=thread-1"
            )
        );
        assert!(header_lines(&seen[0]).contains(&format!("authorization: Bearer {DOOR_KEY}")));
    }

    /// Every annotation route once, so each one's request can be checked.
    async fn call_every_route(client: &HubAnnotationClient) -> Vec<Result<(), HubCallError>> {
        let upload = HubUpload {
            content_type: "image/png",
            bytes: vec![1, 2, 3],
        };
        vec![
            client.intake(json!({ "a": 1 }), "key-1").await.map(drop),
            client.list(OWNER, 7).await.map(drop),
            client.claim(1, OWNER, None).await.map(drop),
            client
                .complete(1, OWNER, None, Some("done"))
                .await
                .map(drop),
            client.release(1, OWNER, None, None, false).await.map(drop),
            client.update(1, OWNER, 2, "new").await.map(drop),
            client.reassign(1, OWNER, 2, OWNER).await.map(drop),
            client.upload_screenshot(1, OWNER, upload).await.map(drop),
            client.download_screenshot(1, OWNER).await.map(drop),
            client.delete(1, OWNER).await.map(drop),
        ]
    }

    /// With the door configured, every annotation route goes to the door's base with its own
    /// `/api/v1/annotations` path and the model key as `Authorization: Bearer`.
    #[tokio::test]
    async fn services_door_sends_annotation_calls_with_the_bearer() {
        let (send, seen) = recording_send(ok_data);
        let transport = services_door_transport_with(DOOR, Some(DOOR_KEY), send).unwrap();
        call_every_route(&HubAnnotationClient::new(transport)).await;
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 10, "one request per route");
        let routes: Vec<_> = seen
            .iter()
            .map(|r| format!("{} {}", r.method, r.url))
            .collect();
        assert_eq!(
            routes,
            [
                "POST http://192.168.64.1:8319/api/v1/annotations",
                "GET http://192.168.64.1:8319/api/v1/annotations?environment_id=env-1&thread_id=thread-1&project_id=7",
                "POST http://192.168.64.1:8319/api/v1/annotations/1/claim",
                "POST http://192.168.64.1:8319/api/v1/annotations/1/complete",
                "POST http://192.168.64.1:8319/api/v1/annotations/1/release",
                "PATCH http://192.168.64.1:8319/api/v1/annotations/1",
                "POST http://192.168.64.1:8319/api/v1/annotations/1/reassign",
                "PUT http://192.168.64.1:8319/api/v1/annotations/1/screenshot?environment_id=env-1&thread_id=thread-1",
                "GET http://192.168.64.1:8319/api/v1/annotations/1/screenshot?environment_id=env-1&thread_id=thread-1",
                "DELETE http://192.168.64.1:8319/api/v1/annotations/1?environment_id=env-1&thread_id=thread-1",
            ]
        );
        for request in seen.iter() {
            let bearer = format!("authorization: Bearer {DOOR_KEY}");
            let lines = header_lines(request);
            assert_eq!(
                lines.iter().filter(|line| **line == bearer).count(),
                1,
                "{lines:?}"
            );
            assert!(
                request
                    .headers
                    .iter()
                    .any(|(name, value)| *name == "authorization"
                        && matches!(value, http_client::HeaderText::Secret { .. })),
                "the bearer is a secret header"
            );
        }
        // The owner is still this server's own id, as the caller gave it.
        let body = String::from_utf8(seen[2].body.clone().unwrap()).unwrap();
        assert!(body.contains(r#""environment_id":"env-1""#), "{body}");
    }

    /// A trailing slash or the default port still names the same door.
    #[test]
    fn services_door_accepts_only_a_private_ipv4_http_base() {
        for (url, base) in [
            ("http://192.168.64.1:8319", "http://192.168.64.1:8319"),
            ("http://192.168.64.1:8319/", "http://192.168.64.1:8319"),
            (" http://10.0.0.2 ", "http://10.0.0.2:80"),
            ("http://172.16.5.4:9000", "http://172.16.5.4:9000"),
        ] {
            assert_eq!(services_door_base(url).as_deref(), Ok(base), "{url}");
        }
    }

    /// A door URL that is not plain http to a private IPv4 address is refused: no client, so
    /// every annotation call fails, and the value is never echoed.
    #[test]
    fn services_door_invalid_url_fails_closed() {
        for url in [
            "http://8.8.8.8:8319",
            "http://hub.orbit",
            "http://localhost:8319",
            "http://127.0.0.1:8319",
            "http://169.254.1.1:8319",
            "http://[fd00::1]:8319",
            "https://192.168.64.1:8319",
            "https://hub.orbit",
            "http://192.168.64.1:8319/api",
            "http://192.168.64.1:8319/?x=1",
            "http://192.168.64.1:8319/#f",
            "http://user:pw@192.168.64.1:8319",
            "ftp://192.168.64.1",
            "garbage",
            "",
        ] {
            let (send, seen) = recording_send(ok_data);
            let refused = services_door_transport_with(url, Some(DOOR_KEY), send);
            let error = refused
                .err()
                .unwrap_or_else(|| panic!("{url} was accepted"));
            assert!(error.contains(SERVICES_URL_VAR), "{error}");
            assert!(url.is_empty() || !error.contains(url.trim()), "{error}");
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn device_command_agents_inherit_the_instance_credential_under_three_names() {
        for name in ["ORBIT_MODEL_KEY", "ANTHROPIC_AUTH_TOKEN", "ROUTER_TOKEN"] {
            let only = |asked: &str| (asked == name).then(|| "synthetic-key".to_owned());
            assert_eq!(inherited_credentials(only), ["synthetic-key"], "{name}");
        }
        let all = |_: &str| Some("synthetic-key".to_owned());
        assert_eq!(inherited_credentials(all), ["synthetic-key"]);
    }

    #[test]
    fn device_session_door_is_the_private_bridge_and_needs_the_key() {
        let door = |url: &str, key: Option<&str>| device_door(url, key, "/bin/conn-server".into());
        let access = door("http://10.253.7.1:8319", Some("synthetic-key")).unwrap();
        assert_eq!(access.door, "http://10.253.7.1:8319");
        assert!(!format!("{access:?}").contains("synthetic-key"));
        for (url, key) in [
            ("https://hub.example", Some("synthetic-key")),
            (
                "http://user:synthetic-key@10.253.7.1:8319",
                Some("synthetic-key"),
            ),
            ("http://10.253.7.1:8319", None),
            ("http://10.253.7.1:8319", Some("")),
        ] {
            let error = door(url, key).unwrap_err();
            assert!(!error.contains("synthetic-key"), "{error}");
        }
    }

    /// A door without its key is no client at all: nothing is sent, not even to the Hub.
    #[test]
    fn services_door_missing_credential_fails_closed() {
        for key in [None, Some(""), Some("   ")] {
            let (send, seen) = recording_send(ok_data);
            let error = services_door_transport_with(DOOR, key, send)
                .err()
                .unwrap_or_else(|| panic!("{key:?} was accepted"));
            assert!(error.contains(MODEL_KEY_VAR), "{error}");
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    /// A refused or timed-out door is a Hub error after one request to the door: nothing goes
    /// to `https://hub.orbit` instead.
    #[tokio::test]
    async fn services_door_broken_connection_fails_closed_without_fallback() {
        let failures = [
            http_client::HttpError::Connect {
                host: "192.168.64.1".into(),
                message: "Connection refused".into(),
            },
            http_client::HttpError::Timeout {
                host: "192.168.64.1".into(),
            },
        ];
        for failure in failures {
            let (send, seen) = recording_send(move |_| Err(failure.clone()));
            let transport = services_door_transport_with(DOOR, Some(DOOR_KEY), send).unwrap();
            let client = HubAnnotationClient::new(transport);
            for result in call_every_route(&client).await {
                assert_eq!(result, Err(HubCallError::Unreachable));
            }
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 10, "one try per call");
            assert!(
                seen.iter().all(|r| r
                    .url
                    .starts_with("http://192.168.64.1:8319/api/v1/annotations")),
                "only the door is asked"
            );
        }
    }

    /// Door calls never go through `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY`, like direct ones.
    #[tokio::test]
    async fn services_door_bypasses_the_http_proxy() {
        let (send, seen) = recording_send(ok_data);
        let transport = services_door_transport_with(DOOR, Some(DOOR_KEY), send).unwrap();
        call_every_route(&HubAnnotationClient::new(transport)).await;
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|r| r.no_proxy),
            "every request skips the proxy"
        );
    }

    /// Without the door, Hub calls go to the Hub exactly as before: the same URL, the same
    /// headers in the same order, no bearer, no proxy.
    #[tokio::test]
    async fn services_door_unset_keeps_direct_calls_unchanged() {
        let (send, seen) = recording_send(ok_data);
        let transport = hub_http_transport(DEFAULT_HUB_URL.to_owned(), None, send);
        let client = HubAnnotationClient::new(transport);
        client.intake(json!({ "a": 1 }), "key-1").await.unwrap();
        let upload = HubUpload {
            content_type: "image/png",
            bytes: vec![1],
        };
        let _ = client.upload_screenshot(1, OWNER, upload).await;
        client.list(OWNER, 7).await.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url, "https://hub.orbit/api/v1/annotations");
        assert_eq!(
            header_lines(&seen[0]),
            [
                "accept: application/json",
                "idempotency-key: key-1",
                "content-type: application/json",
            ]
        );
        assert_eq!(seen[0].body.as_deref(), Some(br#"{"a":1}"#.as_slice()));
        assert_eq!(
            header_lines(&seen[1]),
            ["accept: application/json", "content-type: image/png"]
        );
        assert_eq!(header_lines(&seen[2]), ["accept: application/json"]);
        for request in seen.iter() {
            assert!(request.no_proxy);
            assert_eq!(
                request.timeout,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS)
            );
            assert_eq!(request.max_response_bytes, 4 * 1024 * 1024);
        }
        // The Hub rule is unchanged: plain http only to this machine.
        assert!(hub_transport("http://192.168.64.1:8319").is_err());
        assert!(hub_transport(DEFAULT_HUB_URL).is_ok());
        if std::env::var_os(SERVICES_URL_VAR).is_none() {
            assert!(HubAnnotationClient::for_server().is_ok());
        }
    }

    /// The key shows up in no error, debug output or failure: only in the header the door gets.
    #[tokio::test]
    async fn services_door_never_logs_the_key() {
        let mut texts = Vec::new();
        for url in ["http://8.8.8.8", "garbage", ""] {
            let (send, _) = recording_send(ok_data);
            texts.extend(services_door_transport_with(url, Some(DOOR_KEY), send).err());
        }
        let (send, _) = recording_send(ok_data);
        texts.extend(services_door_transport_with(DOOR, None, send).err());
        let (send, seen) = recording_send(|_| {
            Err(http_client::HttpError::Connect {
                host: "192.168.64.1".into(),
                message: "Connection refused".into(),
            })
        });
        let transport = services_door_transport_with(DOOR, Some(DOOR_KEY), send).unwrap();
        let request = HubRequest {
            accept: Value::ACCEPT,
            max_response_bytes: Value::LIMIT,
            method: "GET",
            path: "/api/v1/annotations".into(),
            body: None,
            upload: None,
            idempotency_key: None,
        };
        texts.extend(transport(request).await.err());
        let client = HubAnnotationClient::new(transport);
        texts.push(format!("{client:?}"));
        texts.push(format!("{:?}", client.list(OWNER, 7).await));
        for request in seen.lock().unwrap().iter() {
            texts.push(format!("{request:?}"));
            texts.push(format!("{:?}", request.headers));
        }
        assert!(texts.len() > 6, "{texts:?}");
        for text in &texts {
            assert!(!text.contains(DOOR_KEY), "the key leaked: {text}");
        }
    }

    /// `ORBIT_HUB_URL` wins over the older `ORBIT_GATEWAY_URL`; anything else names no Hub.
    #[test]
    fn the_configured_hub_is_the_newer_setting_then_the_older_one() {
        for (hub, former, want) in [
            (None, None, None),
            (Some(" "), Some("garbage"), None),
            (
                None,
                Some("http://10.44.0.1:8080/\n"),
                Some("http://10.44.0.1:8080"),
            ),
            (
                Some("https://other.orbit/"),
                Some("http://10.44.0.1:8080"),
                Some("https://other.orbit"),
            ),
            (
                Some("ftp://x"),
                Some("https://older.orbit"),
                Some("https://older.orbit"),
            ),
        ] {
            assert_eq!(
                pick_configured([hub, former]).as_deref(),
                want,
                "hub {hub:?}, gateway {former:?}"
            );
        }
        // Without a setting the default serves, and Orbit counts only once it registered this server.
        assert_eq!(DEFAULT_HUB_URL, "https://hub.orbit");
        assert!(!OrbitAccess::at(None).unwrap().configured);
        assert!(
            OrbitAccess::at(Some("https://other.orbit".to_owned()))
                .unwrap()
                .configured
        );
    }

    /// A held session's bearer comes back from the Hub: only https carries it, or plain
    /// http to this machine (for tests).
    #[test]
    fn held_sessions_come_only_over_protected_addresses() {
        for good in [
            "https://hub.orbit",
            "https://hub.orbit/",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(protected_hub_url(good), "{good}");
            assert!(held_transport(good).is_ok(), "{good}");
        }
        for bad in [
            "http://hub.orbit",
            "http://10.44.0.1",
            "http://192.168.1.5:8080",
            "ftp://gateway.orbit",
            "gateway.orbit",
            "https://",
        ] {
            assert!(!protected_hub_url(bad), "{bad}");
            assert!(held_transport(bad).is_err(), "{bad}");
        }
    }

    /// A setting naming a plain-http Hub turns Orbit off for peer links, never on.
    #[test]
    fn a_plain_http_hub_is_refused() {
        let refused = OrbitAccess::at(Some("http://gateway.example".to_owned())).unwrap_err();
        assert!(refused.contains("neither https"), "{refused}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn held_session_polls_the_core_operation_after_acceptance() {
        use laravel::http::client::{fake, response, sequence};

        const BASE: &str = "https://hub.orbit";
        const SESSION: &str = "https://hub.orbit/api/v1/conn/environments/env-1/session";
        const HOLD: &str =
            "https://hub.orbit/api/v1/operations/0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let expires_at = "2026-12-10T00:00:00Z";
            let http = fake()
                .with(
                    SESSION,
                    sequence()
                        .push(response().status(202).json(hold_operation(
                            HOLD_ID,
                            HOLD_KIND,
                            "running",
                            Value::Null,
                            Value::Null,
                            1,
                        )))
                        .push(held_answer("env-1", "test", json!(expires_at))),
                )
                .with(HOLD, succeeded(HOLD_ID))
                .prevent_stray_requests();

            Hub::new(held_transport(BASE).unwrap())
                .held_session("env-1", None)
                .await
                .unwrap();
            let requests = http.sent();
            let routes: Vec<_> = requests
                .iter()
                .map(|r| (r.method().as_str(), r.url()))
                .collect();
            assert_eq!(routes, [("GET", SESSION), ("GET", HOLD), ("GET", SESSION)]);
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_transport_talks_json_through_laravel_http_client() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        let (status, body) = app
            .scope(async || {
                let http = laravel::http::client::fake()
                    .with(
                        "hub.orbit/api/v1/nodes",
                        json!({"data": [{"environment_id": "env-1", "label": "Box", "url": "https://box.orbit", "status": "registered"}]}),
                    )
                    .prevent_stray_requests();
                let transport = http_transport("https://hub.orbit/");
                let answer = transport("GET", "/api/v1/nodes".to_owned())
                    .await
                    .expect("faked transport call");
                http.assert_sent(|request| {
                    request.url() == "https://hub.orbit/api/v1/nodes"
                        && request.has_header("accept", "application/json")
                });
                answer
            })
            .await;
        assert_eq!(status, 200, "Hub status");
        let parsed: Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(parsed["data"][0]["environment_id"], "env-1");
    }

    /// A Hub that answers each path from `answer`, recording the paths asked.
    fn canned(
        answer: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static,
    ) -> (Hub, Arc<std::sync::Mutex<Vec<String>>>) {
        let asked: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = asked.clone();
        let answer = Arc::new(answer);
        let transport: Transport = Arc::new(move |_method, path| {
            seen.lock().unwrap().push(path.clone());
            let (status, body) = answer(&path);
            Box::pin(async move { Ok((status, body.to_string())) })
        });
        (Hub::new(transport), asked)
    }

    fn session(expires_at: Value) -> Value {
        json!({"data": {"environment_id": "env-1", "url": "http://10.44.0.7:3800",
            "token_type": "Bearer", "access_token": "test", "expires_at": expires_at}})
    }

    /// Orbit 0.1.0 hands out held sessions with `"expires_at": null`: one without an end.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_may_have_no_end() {
        let (hub, _) = canned(|_| (200, session(Value::Null)));
        let held = hub.held_session("env-1", None).await.unwrap();
        assert_eq!(held.expires_at_ms, NO_EXPIRY_MS);
        assert_eq!(held.url, "http://10.44.0.7:3800");
        assert_eq!(
            conn_support::time::iso_from_ms(held.expires_at_ms),
            "+275760-09-13T00:00:00.000Z"
        );

        let (hub, _) = canned(|_| (200, session(json!("2099-01-01T00:00:00.000Z"))));
        let held = hub.held_session("env-1", None).await.unwrap();
        assert_eq!(
            conn_support::time::iso_from_ms(held.expires_at_ms),
            "2099-01-01T00:00:00.000Z"
        );

        // Not timestamp-shaped (the policy), shaped but no time (here), not a string (decode).
        for (odd, expected) in [
            (json!("soon"), "ExpiresAt"),
            (json!("9999-99-99T99:99:99Z"), "adapter"),
            (json!(5), "Json"),
        ] {
            let (hub, _) = canned(move |_| (200, session(odd.clone())));
            let error = hub.held_session("env-1", None).await.unwrap_err();
            match (expected, &error) {
                ("adapter", HeldReadError::ExpiresAt) => {}
                (
                    "ExpiresAt",
                    HeldReadError::Hold(HoldError::Malformed {
                        reason: Malformed::ExpiresAt,
                        ..
                    }),
                )
                | (
                    "Json",
                    HeldReadError::Hold(HoldError::Malformed {
                        reason: Malformed::Json { .. },
                        ..
                    }),
                ) => {}
                _ => panic!("{expected}: {error:?}"),
            }
        }
    }

    /// Environments come from the Node and Instance lists, every page of each. A row without
    /// a server, an inactive Instance or a malformed row hides only itself.
    #[tokio::test(flavor = "current_thread")]
    async fn environments_come_from_nodes_and_instances() {
        let (hub, asked) = canned(|path| match path {
            "/api/v1/nodes?limit=200" => (
                200,
                json!({"data": [
                    {"name": "beast", "host": "10.44.0.7", "conn": {
                        "environment_id": "env-beast", "label": "beast",
                        "url": "http://10.44.0.7:3773", "is_primary_agent": false}},
                    {"name": "app-prod", "host": "10.44.0.4", "conn": null},
                ], "meta": {"next_cursor": "6265617374"}}),
            ),
            "/api/v1/nodes?limit=200&cursor=6265617374" => (
                200,
                json!({"data": [
                    {"name": "mac", "host": "10.44.0.2", "conn": {
                        "environment_id": "env-mac", "label": "",
                        "url": "http://10.44.0.2:3773"}},
                    {"name": "odd", "conn": {"environment_id": 5}},
                ], "meta": {"next_cursor": null}}),
            ),
            "/api/v1/instances?limit=200" => (
                200,
                json!({"data": [
                    {"id": 11, "project": "nckrtl", "name": "default", "status": "active",
                        "power": "awake", "domain": "nckrtl.test",
                        "conn": {"environment_id": "env-11", "url": "http://10.44.0.7:3800"}},
                    {"id": 14, "project": "nckrtl", "name": "feature", "status": "active",
                        "power": "asleep",
                        "conn": {"environment_id": "env-14", "url": "http://10.44.0.7:3801"}},
                    {"id": 15, "name": "new", "status": "active", "conn": null},
                    {"id": 16, "name": "going", "status": "removing",
                        "conn": {"environment_id": "env-16", "url": "http://10.44.0.7:3802"}},
                ], "meta": {"next_cursor": null}}),
            ),
            other => panic!("unexpected path {other}"),
        });
        let environments = hub.environments().await.unwrap();
        let shown: Vec<_> = environments
            .iter()
            .map(|e| {
                (
                    e.environment_id.as_str(),
                    e.label.as_str(),
                    e.url.as_str(),
                    e.status.as_str(),
                    e.power_state.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "env-beast",
                    "beast",
                    "http://10.44.0.7:3773",
                    "registered",
                    None
                ),
                (
                    "env-mac",
                    "mac",
                    "http://10.44.0.2:3773",
                    "registered",
                    None
                ),
                (
                    "env-11",
                    "default",
                    "http://10.44.0.7:3800",
                    "registered",
                    None
                ),
                (
                    "env-14",
                    "feature",
                    "http://10.44.0.7:3801",
                    "registered",
                    Some("stopped")
                ),
            ]
        );
        assert_eq!(asked.lock().unwrap().len(), 3);
    }

    /// A cursor seen before ends the list as unreadable rather than looping.
    #[tokio::test(flavor = "current_thread")]
    async fn a_repeated_cursor_is_refused() {
        let (hub, _) = canned(|_| (200, json!({"data": [], "meta": {"next_cursor": "a"}})));
        let error = hub.environments().await.unwrap_err();
        assert_eq!(error.code, "gateway.response_invalid");
    }

    // ---- The held-session read on the shared policy, on a paused clock ----

    use conn_hub_api::held_session::{Malformed, OperationId};

    const HOLD_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
    const OTHER_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6b";
    const THIRD_ID: &str = "0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6c";
    const HOLD_KIND: &str = held_session::HOLD_KIND;
    const SESSION_PATH: &str = "/api/v1/conn/environments/env-1/session";
    /// A synthetic secret. It must never reach an error, `Debug` or a message.
    const CANARY: &str = "canary-SECRET-5e1d07";

    fn op_path(id: &str) -> String {
        format!("/api/v1/operations/{id}")
    }

    /// A `conn.session_hold` Operation as the deployed Hub sends it: every field of
    /// `Operation`, a UUID id, `error_code`, and `input` naming the Instance and consumer.
    fn hold_operation(
        id: &str,
        kind: &str,
        status: &str,
        result: Value,
        error_code: Value,
        poll_after_seconds: i64,
    ) -> Value {
        let finished = !matches!(status, "queued" | "running");
        json!({"data": {
            "id": id, "node": "dev", "kind": kind,
            "input": {"held_id": 1, "instance_id": 11, "consumer": "node:agent"},
            "status": status, "result": result,
            "error": if error_code.is_null() { Value::Null } else { json!(format!("{CANARY} failed")) },
            "error_code": error_code,
            "created_at": "2026-12-01T00:00:00+00:00",
            "finished_at": if finished { json!("2026-12-01T00:00:01+00:00") } else { Value::Null },
            "poll_after_seconds": if finished { Value::Null } else { json!(poll_after_seconds) },
            "progress": []
        }})
    }

    fn succeeded(id: &str) -> Value {
        hold_operation(
            id,
            HOLD_KIND,
            "succeeded",
            json!({"instance_id": 11, "consumer": "node:agent", "session_id": OTHER_ID}),
            Value::Null,
            0,
        )
    }

    fn held_answer(environment: &str, token: &str, expires_at: Value) -> Value {
        json!({"data": {"environment_id": environment, "url": "http://10.44.0.7:3800",
            "token_type": "Bearer", "access_token": token, "expires_at": expires_at}})
    }

    fn refusal(code: &str) -> Value {
        json!({"error": {"code": code, "message": format!("{CANARY} in the message")}})
    }

    /// One scripted Hub answer: a status and body, a transport failure, or no answer.
    #[derive(Clone)]
    enum Reply {
        Answer(u16, String),
        Unreachable,
        Hang,
    }

    fn reply(status: u16, body: Value) -> Reply {
        Reply::Answer(status, body.to_string())
    }

    /// When (since the start, on the tokio clock) each path was asked.
    type Seen = Arc<std::sync::Mutex<Vec<(String, Duration)>>>;

    /// A Hub that answers from `script` in order, each answer for the path it names. A
    /// request the script does not expect fails the test.
    fn scripted(script: Vec<(String, Reply)>) -> (Hub, Seen) {
        let script = Arc::new(std::sync::Mutex::new(
            script
                .into_iter()
                .collect::<std::collections::VecDeque<_>>(),
        ));
        dynamic(move |path, _| {
            let (expected, reply) = script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected request {path}"));
            assert_eq!(path, expected, "request order");
            reply
        })
    }

    /// A Hub that answers each request with `answer(path, n)`, `n` counting requests.
    fn dynamic(answer: impl Fn(&str, usize) -> Reply + Send + Sync + 'static) -> (Hub, Seen) {
        let seen: Seen = Arc::default();
        let start = tokio::time::Instant::now();
        let answer = Arc::new(answer);
        let recorded = seen.clone();
        let transport: Transport = Arc::new(move |method, path| {
            assert_eq!(method, "GET", "only reads: no pairing, no wake");
            let n = {
                let mut seen = recorded.lock().unwrap();
                seen.push((path.clone(), start.elapsed()));
                seen.len() - 1
            };
            let reply = answer(&path, n);
            Box::pin(async move {
                match reply {
                    Reply::Answer(status, body) => Ok((status, body)),
                    Reply::Unreachable => Err(format!("connect failed {CANARY}")),
                    Reply::Hang => std::future::pending().await,
                }
            })
        });
        (Hub::new(transport), seen)
    }

    fn paths(seen: &Seen) -> Vec<String> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(p, _)| p.clone())
            .collect()
    }

    fn times(seen: &Seen) -> Vec<u64> {
        seen.lock()
            .unwrap()
            .iter()
            .map(|(_, t)| t.as_secs())
            .collect()
    }

    fn hold_error(error: HeldReadError) -> HoldError {
        match error {
            HeldReadError::Hold(hold) => hold,
            other => panic!("not a policy end: {other:?}"),
        }
    }

    fn uuid(id: &str) -> OperationId {
        OperationId::parse(id).unwrap()
    }

    /// An error never carries the canary, in `Debug`, `Display` or the agent's message.
    fn assert_clean(error: &HeldReadError) {
        let message = session_failure(error, "env-1").message;
        for shown in [format!("{error:?}"), message] {
            assert!(!shown.contains(CANARY), "{shown}");
            assert!(!shown.contains("canary"), "{shown}");
        }
        if let HeldReadError::Hold(hold) = error {
            assert!(!hold.to_string().contains(CANARY), "{hold}");
        }
    }

    /// A held session at once: one read, the deployed shape, no wait.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_immediate_session_is_one_read() {
        let (hub, seen) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, held_answer("env-1", "held-1", Value::Null)),
        )]);
        let held = hub.held_session("env-1", None).await.unwrap();
        assert_eq!(held.url, "http://10.44.0.7:3800");
        assert_eq!(held.token, Secret::new("held-1"));
        assert_eq!(held.expires_at_ms, NO_EXPIRY_MS);
        assert_eq!(times(&seen), [0]);
    }

    /// `202` starts a hold Operation: it is followed by its UUID at its `poll_after_seconds`,
    /// and on success the session is read again at once.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_pending_session_follows_its_operation_then_reads_again() {
        let (hub, seen) = scripted(vec![
            (
                SESSION_PATH.into(),
                reply(
                    202,
                    hold_operation(HOLD_ID, HOLD_KIND, "running", Value::Null, Value::Null, 3),
                ),
            ),
            (
                op_path(HOLD_ID),
                reply(
                    200,
                    hold_operation(HOLD_ID, HOLD_KIND, "running", Value::Null, Value::Null, 1),
                ),
            ),
            (op_path(HOLD_ID), reply(200, succeeded(HOLD_ID))),
            (
                SESSION_PATH.into(),
                reply(
                    200,
                    held_answer("env-1", "held-1", json!("2099-01-01T00:00:00Z")),
                ),
            ),
        ]);
        let held = hub.held_session("env-1", None).await.unwrap();
        assert_eq!(held.token, Secret::new("held-1"));
        assert_eq!(times(&seen), [0, 3, 4, 4]);
    }

    /// Only `409 conn.session_pending` is retried, every 2 seconds, and one 60-second deadline
    /// covers every read and wait: nothing resets it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn session_pending_retries_until_one_overall_deadline() {
        let started = tokio::time::Instant::now();
        let (hub, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let error = hub.held_session("env-1", None).await.unwrap_err();
        assert_eq!(
            hold_error(error.clone()),
            HoldError::TimedOut { operation_id: None }
        );
        assert!(error.timed_out());
        let at = times(&seen);
        assert_eq!(at, (0..30).map(|n| n * 2).collect::<Vec<_>>(), "every 2 s");
        assert!(started.elapsed() <= held_session::MAX_DEADLINE);
        assert_clean(&error);
    }

    /// A caller's shorter limit bounds the whole read.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_shorter_limit_bounds_the_whole_read() {
        let started = tokio::time::Instant::now();
        let (hub, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let error = hub
            .held_session("env-1", Some(Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(error.timed_out());
        assert_eq!(times(&seen), [0, 2, 4]);
        assert!(started.elapsed() <= Duration::from_secs(5));

        // A longer limit than the policy's is cut to 60 s.
        let started = tokio::time::Instant::now();
        let (hub, _) = dynamic(|_, _| Reply::Hang);
        let error = hub
            .held_session("env-1", Some(Duration::from_secs(600)))
            .await
            .unwrap_err();
        assert!(error.timed_out());
        assert_eq!(started.elapsed(), held_session::MAX_DEADLINE);
    }

    /// A request that never answers is cut at the deadline, and the error names the Operation
    /// being followed.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_hanging_request_ends_at_the_deadline() {
        let started = tokio::time::Instant::now();
        let (hub, _) = scripted(vec![
            (
                SESSION_PATH.into(),
                reply(
                    202,
                    hold_operation(HOLD_ID, HOLD_KIND, "running", Value::Null, Value::Null, 2),
                ),
            ),
            (op_path(HOLD_ID), Reply::Hang),
        ]);
        let error = hub.held_session("env-1", None).await.unwrap_err();
        assert_eq!(
            hold_error(error.clone()),
            HoldError::TimedOut {
                operation_id: Some(uuid(HOLD_ID))
            }
        );
        assert_eq!(started.elapsed(), held_session::MAX_DEADLINE);
        let failure = session_failure(&error, "env-1");
        assert!(failure.message.contains(HOLD_ID), "{}", failure.message);
    }

    /// No count of Operations caps the read: a third Operation is followed too, a later
    /// success paced by 2 s, all inside the one deadline.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn operations_are_not_capped_at_two() {
        let started_op = |id| {
            reply(
                202,
                hold_operation(id, HOLD_KIND, "running", Value::Null, Value::Null, 1),
            )
        };
        let (hub, seen) = scripted(vec![
            (SESSION_PATH.into(), started_op(HOLD_ID)),
            (op_path(HOLD_ID), reply(200, succeeded(HOLD_ID))),
            (SESSION_PATH.into(), started_op(OTHER_ID)),
            (op_path(OTHER_ID), reply(200, succeeded(OTHER_ID))),
            (SESSION_PATH.into(), started_op(THIRD_ID)),
            (op_path(THIRD_ID), reply(200, succeeded(THIRD_ID))),
            (
                SESSION_PATH.into(),
                reply(200, held_answer("env-1", "held-3", Value::Null)),
            ),
        ]);
        let held = hub.held_session("env-1", None).await.unwrap();
        assert_eq!(held.token, Secret::new("held-3"));
        assert_eq!(times(&seen), [0, 1, 1, 2, 4, 5, 7]);
    }

    /// The Operation a `202` names is checked: its id, its kind and its destination.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_followed_operation_must_be_the_one_started() {
        let running =
            |id: &str, kind: &str| hold_operation(id, kind, "running", Value::Null, Value::Null, 1);
        let mut other_instance = running(HOLD_ID, HOLD_KIND);
        other_instance["data"]["input"]["instance_id"] = json!(12);
        let mut other_consumer = succeeded(HOLD_ID);
        other_consumer["data"]["result"]["consumer"] = json!("node:else");
        let mut not_uuid = running(HOLD_ID, HOLD_KIND);
        not_uuid["data"]["id"] = json!("7");
        let cases = [
            (
                "wrong kind on 202",
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(202, running(HOLD_ID, "instance.wake")),
                )],
                HoldError::Mismatch {
                    field: Mismatch::OperationKind,
                },
            ),
            (
                "another id shown",
                vec![
                    (
                        SESSION_PATH.to_owned(),
                        reply(202, running(HOLD_ID, HOLD_KIND)),
                    ),
                    (op_path(HOLD_ID), reply(200, running(OTHER_ID, HOLD_KIND))),
                ],
                HoldError::Mismatch {
                    field: Mismatch::OperationId,
                },
            ),
            (
                "another kind shown",
                vec![
                    (
                        SESSION_PATH.to_owned(),
                        reply(202, running(HOLD_ID, HOLD_KIND)),
                    ),
                    (
                        op_path(HOLD_ID),
                        reply(200, running(HOLD_ID, "conn.pairing_revoke")),
                    ),
                ],
                HoldError::Mismatch {
                    field: Mismatch::OperationKind,
                },
            ),
            (
                "another Instance shown",
                vec![
                    (
                        SESSION_PATH.to_owned(),
                        reply(202, running(HOLD_ID, HOLD_KIND)),
                    ),
                    (op_path(HOLD_ID), reply(200, other_instance)),
                ],
                HoldError::Mismatch {
                    field: Mismatch::InstanceId,
                },
            ),
            (
                "another consumer in the result",
                vec![
                    (
                        SESSION_PATH.to_owned(),
                        reply(202, running(HOLD_ID, HOLD_KIND)),
                    ),
                    (op_path(HOLD_ID), reply(200, other_consumer)),
                ],
                HoldError::Mismatch {
                    field: Mismatch::Consumer,
                },
            ),
            (
                "an id that is no UUID",
                vec![(SESSION_PATH.to_owned(), reply(202, not_uuid))],
                HoldError::Malformed {
                    stage: Stage::Operation,
                    status: 202,
                    reason: Malformed::OperationId,
                },
            ),
            (
                "a session for another environment",
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(200, held_answer("env-2", "held-1", Value::Null)),
                )],
                HoldError::Mismatch {
                    field: Mismatch::EnvironmentId,
                },
            ),
        ];
        for (name, script, expected) in cases {
            let (hub, _) = scripted(script);
            let error = hub.held_session("env-1", None).await.unwrap_err();
            assert_eq!(hold_error(error.clone()), expected, "{name}");
            assert_eq!(session_failure(&error, "env-1").reason, "orbit", "{name}");
            assert_clean(&error);
        }
    }

    /// A failed or cancelled Operation, a refusal, and every 409 but `conn.session_pending`
    /// end the read at once, typed, with no second request.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn terminal_answers_end_the_read_typed() {
        let started = || {
            (
                SESSION_PATH.to_owned(),
                reply(
                    202,
                    hold_operation(HOLD_ID, HOLD_KIND, "running", Value::Null, Value::Null, 1),
                ),
            )
        };
        let ended = |status: &str, code: Value| {
            (
                op_path(HOLD_ID),
                reply(
                    200,
                    hold_operation(HOLD_ID, HOLD_KIND, status, Value::Null, code, 0),
                ),
            )
        };
        let code = |c: &str| held_session::ErrorCode::parse(c).unwrap();
        let cases = [
            (
                vec![started(), ended("failed", json!("conn.environment_asleep"))],
                HoldError::OperationFailed {
                    operation_id: uuid(HOLD_ID),
                    code: Some(code("conn.environment_asleep")),
                },
                "orbit",
                "asleep",
            ),
            (
                vec![started(), ended("failed", json!("Not A Code!"))],
                HoldError::OperationFailed {
                    operation_id: uuid(HOLD_ID),
                    code: None,
                },
                "orbit",
                HOLD_ID,
            ),
            (
                vec![started(), ended("cancelled", Value::Null)],
                HoldError::OperationCancelled {
                    operation_id: uuid(HOLD_ID),
                },
                "orbit",
                "cancelled",
            ),
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(403, refusal("node_access.required")),
                )],
                HoldError::Denied {
                    stage: Stage::Session,
                    code: code("node_access.required"),
                },
                "node_access",
                "node access",
            ),
            // Access revoked while the Operation runs.
            (
                vec![
                    started(),
                    (
                        op_path(HOLD_ID),
                        reply(403, refusal("node_access.required")),
                    ),
                ],
                HoldError::Denied {
                    stage: Stage::Operation,
                    code: code("node_access.required"),
                },
                "node_access",
                "node access",
            ),
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(409, refusal("conn.environment_unavailable")),
                )],
                HoldError::Conflict {
                    code: code("conn.environment_unavailable"),
                },
                "orbit",
                "not available",
            ),
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(409, refusal("conn.admin_session_expired")),
                )],
                HoldError::Conflict {
                    code: code("conn.admin_session_expired"),
                },
                "orbit",
                "admin session",
            ),
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(502, refusal("conn.session_failed")),
                )],
                HoldError::UpstreamFailed {
                    code: code("conn.session_failed"),
                },
                "orbit",
                "could not open",
            ),
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(404, refusal("resource.not_found")),
                )],
                HoldError::NotFound {
                    stage: Stage::Session,
                    code: code("resource.not_found"),
                },
                "unknown_link",
                "Neither a link here",
            ),
            // An unknown 409 code is ended, and never shown.
            (
                vec![(
                    SESSION_PATH.to_owned(),
                    reply(409, refusal("weird.leaked-code")),
                )],
                HoldError::Conflict {
                    code: code("weird.leaked-code"),
                },
                "orbit",
                "could not open",
            ),
        ];
        for (script, expected, reason, words) in cases {
            let expected_requests = script.len();
            let (hub, seen) = scripted(script);
            let error = hub.held_session("env-1", None).await.unwrap_err();
            assert_eq!(hold_error(error.clone()), expected);
            assert_eq!(paths(&seen).len(), expected_requests, "{expected:?}");
            let failure = session_failure(&error, "env-1");
            assert_eq!(failure.reason, reason, "{expected:?}");
            assert!(failure.message.contains(words), "{}", failure.message);
            assert!(!failure.message.contains("weird"), "{}", failure.message);
            assert_clean(&error);
        }
    }

    /// The status is the Hub's own: a held session's body under another status is never
    /// taken as a session, and a refusal's body under 200 is not a refusal.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_status_decides_before_the_body() {
        for status in [201, 204, 401, 500, 503] {
            let (hub, _) = scripted(vec![(
                SESSION_PATH.into(),
                reply(status, held_answer("env-1", CANARY, Value::Null)),
            )]);
            let error = hub.held_session("env-1", None).await.unwrap_err();
            assert!(
                matches!(
                    hold_error(error.clone()),
                    HoldError::UnexpectedStatus {
                        stage: Stage::Session,
                        status: s,
                    } if s == status
                ),
                "{status}: {error:?}"
            );
            assert_clean(&error);
        }
        let (hub, _) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, refusal(held_session::SESSION_PENDING)),
        )]);
        let error = hub.held_session("env-1", None).await.unwrap_err();
        assert!(
            matches!(
                hold_error(error.clone()),
                HoldError::Malformed {
                    status: 200,
                    reason: Malformed::Json { .. },
                    ..
                }
            ),
            "{error:?}"
        );
    }

    /// Malformed answers that carry a synthetic secret end the read without it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn malformed_answers_never_show_what_they_carry() {
        let mut spaced = held_answer("env-1", &format!("{CANARY} x"), Value::Null);
        spaced["data"]["token_type"] = json!("Bearer");
        let mut basic = held_answer("env-1", CANARY, Value::Null);
        basic["data"]["token_type"] = json!("Basic");
        let replies = [
            reply(200, spaced),
            reply(200, basic),
            Reply::Answer(200, format!("{{\"data\": {{\"access_token\": \"{CANARY}")),
            Reply::Answer(403, format!("<html>{CANARY}</html>")),
            reply(409, json!({"error": {"code": CANARY, "message": CANARY}})),
            reply(200, held_answer("env-1", "", Value::Null)),
        ];
        for answer in replies {
            let (hub, _) = scripted(vec![(SESSION_PATH.into(), answer)]);
            let error = hub.held_session("env-1", None).await.unwrap_err();
            assert!(
                matches!(error, HeldReadError::Hold(HoldError::Malformed { .. })),
                "{error:?}"
            );
            assert_clean(&error);
            assert_eq!(session_failure(&error, "env-1").reason, "orbit");
        }
        // A transport failure keeps none of its text either.
        let (hub, _) = scripted(vec![(SESSION_PATH.into(), Reply::Unreachable)]);
        let error = hub.held_session("env-1", None).await.unwrap_err();
        assert_eq!(error, HeldReadError::Unreachable);
        assert_clean(&error);
        // A session's bearer never shows in `Debug`.
        let (hub, _) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, held_answer("env-1", CANARY, Value::Null)),
        )]);
        let held = hub.held_session("env-1", None).await.unwrap();
        assert!(!format!("{held:?}").contains(CANARY));
    }

    /// An environment id that cannot name one never reaches the Hub.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_unusable_environment_id_is_not_sent() {
        let (hub, seen) = scripted(vec![]);
        for id in ["", "a b", "a\nb"] {
            assert_eq!(
                hub.held_session(id, None).await.unwrap_err(),
                HeldReadError::Target
            );
        }
        assert!(paths(&seen).is_empty());
        // A slash is percent-encoded into one path segment.
        let (hub, seen) = scripted(vec![(
            "/api/v1/conn/environments/a%2Fb/session".into(),
            reply(404, refusal("resource.not_found")),
        )]);
        hub.held_session("a/b", None).await.unwrap_err();
        assert_eq!(paths(&seen).len(), 1);
    }

    /// Dropping the read cancels it: nothing more is asked of the Hub.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_dropped_read_asks_nothing_more() {
        let (hub, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let cut =
            tokio::time::timeout(Duration::from_secs(3), hub.held_session("env-1", None)).await;
        assert!(cut.is_err(), "the read outlived its caller");
        let asked = paths(&seen).len();
        assert_eq!(asked, 2);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(paths(&seen).len(), asked, "a dropped read kept polling");
    }
}

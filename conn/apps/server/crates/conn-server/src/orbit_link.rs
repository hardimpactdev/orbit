//! `conn-server environment link-orbit`: links this environment to a T3 server Orbit lists,
//! without the pairing code leaving this process, as T3's `OrbitEnvironmentLink.ts` does. As
//! its own Node, the server asks the Orbit Gateway (`/api/v1/conn`) for a one-time pairing
//! link, takes the code from it and links with [`PeerLinks`]. The code and the link never
//! reach the result, an error, a log or storage.
//!
//! The same Gateway client serves [`PeerLinks`] on demand: `GET /api/v1/nodes` and
//! `GET /api/v1/instances` list the host and container environments this Node may reach, and
//! `GET /api/v1/conn/environments/{id}/session` hands out this Node's held session there
//! ([`Gateway::held_session`]). Its bearer stays in memory.
//!
//! Orbit knows callers by their WireGuard address, so the request carries no credential. It
//! goes through `crate::services::http_client` (`laravel::http::client::Client`), which
//! trusts the OS CA store natively via `rustls-platform-verifier` (including Orbit's root CA)
//! and never follows redirects (`Policy::none()`).

use std::{path::Path, sync::Arc, time::Duration};

use conn_gateway_api::held_session::{
    self, HeldSessionFlow, HoldError, HoldTarget, Mismatch, Stage, Step,
};
use conn_source_control::Secret;
use laravel::http::client::Client;
use serde_json::{Value, json};

use crate::{
    peers::{LinkInput, PeerLinkError, PeerLinks},
    services::http_client::{self, HttpRequest, Method},
};

pub const DEFAULT_GATEWAY_URL: &str = "https://gateway.orbit";
const REQUEST_TIMEOUT_SECONDS: u64 = 60;
/// How long a pairing's Operation is followed (`OPERATION_TIMEOUT_MS`).
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_POLL: Duration = Duration::from_millis(500);
const MAX_POLL: Duration = Duration::from_secs(15);
/// The largest Gateway answer read.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Rows asked per page of a Gateway list, and the most pages read of one list.
const LIST_PAGE_LIMIT: u32 = 200;
const MAX_LIST_PAGES: usize = 50;
/// The end of a held session Orbit gives without one (`"expires_at": null`): the latest time
/// a JavaScript `Date` holds, so the wire form stays valid. Such a session lasts until the
/// environment refuses it; then it is read again.
pub(crate) const NO_EXPIRY_MS: u64 = 8_640_000_000_000_000;

/// `OrbitEnvironmentLinkError`: a code scripts branch on and a message that says what to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrbitLinkError {
    pub code: &'static str,
    pub message: String,
}

fn link_error(code: &'static str, message: impl Into<String>) -> OrbitLinkError {
    OrbitLinkError {
        code,
        message: message.into(),
    }
}

/// `OrbitGatewayError`: the Gateway's code, or `gateway.unreachable` /
/// `gateway.response_invalid`, and its details. Never the Gateway's body.
#[derive(Clone, Debug)]
pub(crate) struct GatewayError {
    pub(crate) code: String,
    pub(crate) details: Value,
}

fn gateway_error(code: &str) -> GatewayError {
    GatewayError {
        code: code.to_owned(),
        details: json!({}),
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
    /// A request did not reach the Gateway, or its answer was too large.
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

/// A Gateway transport: `(method, absolute API path)` to `(status, body)`, or `Err` when
/// the Gateway could not be reached.
pub type Transport = Arc<
    dyn Fn(&'static str, String) -> conn_engine::BoxFuture<'static, Result<(u16, String), String>>
        + Send
        + Sync,
>;

/// `OrbitGateway.request` through `laravel::http::client::Client` (trusting OS/Orbit CAs).
pub fn http_transport(gateway_url: &str) -> Transport {
    let base = gateway_url.trim_end_matches('/').to_owned();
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
pub(crate) fn protected_gateway_url(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" => u.host_str().is_some_and(crate::peers::is_loopback_host),
        _ => false,
    })
}

/// The transport for held sessions: `gateway_url` must be protected, requests never go
/// through `HTTP_PROXY`/`ALL_PROXY` (an answer holds a bearer), and `client`, when given, is
/// a managed target's lab-CA client (which bypasses proxies too).
pub(crate) fn held_transport(
    gateway_url: &str,
    client: Option<Client>,
) -> Result<Transport, String> {
    if !protected_gateway_url(gateway_url) {
        return Err(format!(
            "the Orbit Gateway address {gateway_url} is neither https nor this machine"
        ));
    }
    let base = gateway_url.trim_end_matches('/').to_owned();
    Ok(Arc::new(move |method, path| {
        let url = format!("{base}{path}");
        let client = client.clone();
        Box::pin(async move {
            let method = Method::from_bytes(method.as_bytes())
                .map_err(|e| format!("Invalid HTTP method: {e}"))?;
            let request = HttpRequest::new(method, url)
                .header("accept", "application/json")
                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
                .max_response_bytes(MAX_RESPONSE_BYTES)
                .no_proxy();
            let response = match &client {
                Some(client) => http_client::send_with_client(client, request).await,
                None => http_client::send(request).await,
            }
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

/// The Gateway client, as far as links need it (`createOrbitGatewayClient`).
pub(crate) struct Gateway {
    transport: Transport,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway").finish_non_exhaustive()
    }
}

impl Gateway {
    pub(crate) fn new(transport: Transport) -> Self {
        Self { transport }
    }

    /// One call: the envelope's `data`, or the Gateway's error.
    async fn call(&self, method: &'static str, path: String) -> Result<Value, GatewayError> {
        let mut envelope = self.call_envelope(method, path).await?;
        Ok(envelope["data"].take())
    }

    /// One call: the whole envelope, which holds `data`, or the Gateway's error.
    async fn call_envelope(
        &self,
        method: &'static str,
        path: String,
    ) -> Result<Value, GatewayError> {
        let (status, body) = (self.transport)(method, path)
            .await
            .map_err(|_| gateway_error("gateway.unreachable"))?;
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let error = &parsed["error"];
            return Err(GatewayError {
                code: error["code"]
                    .as_str()
                    .unwrap_or("gateway.request_failed")
                    .to_owned(),
                details: error
                    .get("details")
                    .filter(|d| d.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
        }
        if parsed.is_object() && parsed.get("data").is_some() {
            Ok(parsed)
        } else {
            Err(gateway_error("gateway.response_invalid"))
        }
    }

    /// Every row of the list at `path`, following `meta.next_cursor`.
    async fn list(&self, path: &str) -> Result<Vec<Value>, GatewayError> {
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
                return Err(gateway_error("gateway.response_invalid"));
            };
            rows.extend(data);
            match envelope.get("meta").and_then(|m| m.get("next_cursor")) {
                None | Some(Value::Null) => return Ok(rows),
                Some(Value::String(next)) if cursors.insert(next.clone()) => {
                    cursor = Some(next.clone());
                }
                Some(_) => return Err(gateway_error("gateway.response_invalid")),
            }
        }
        Err(gateway_error("gateway.response_invalid"))
    }

    /// Every environment this Node may reach: host Nodes and container Instances that run a
    /// Conn server. A row this version cannot read, or one without a server (`conn: null`), is
    /// left out, so one odd row hides only itself.
    pub(crate) async fn environments(&self) -> Result<Vec<OrbitEnvironment>, GatewayError> {
        let (nodes, instances) =
            tokio::try_join!(self.list("/api/v1/nodes"), self.list("/api/v1/instances"))?;
        let mut environments: Vec<OrbitEnvironment> =
            nodes.iter().filter_map(node_environment).collect();
        environments.extend(instances.iter().filter_map(instance_environment));
        Ok(environments)
    }

    /// This Node's held session on `environment_id`, read by the shared held-session policy
    /// (`conn_gateway_api::held_session`). This is only its transport: each request is bounded
    /// by the time the policy gives it, each wait sleeps on the tokio clock, and the status goes
    /// to the policy as the Gateway sent it. The whole read ends within `limit`, at most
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

    /// Mints a one-time pairing link, following the Gateway's Operation. Returns the link and
    /// the environment it pairs with.
    async fn pair(&self, environment_id: &str) -> Result<(String, String), GatewayError> {
        let path = format!(
            "/api/v1/conn/environments/{}/pairings",
            conn_support::ids::encode_component(environment_id)
        );
        let mut data = self.call("POST", path.clone()).await?;
        // The Gateway mints the link in an Operation (202). Follow it, then read the link once.
        if !data["pairing_url"].is_string() {
            let operation = self.settle(data).await?;
            let Some(pairing) = operation["result"]["pairing_id"].as_u64() else {
                return Err(gateway_error("gateway.response_invalid"));
            };
            data = self.call("GET", format!("{path}/{pairing}")).await?;
        }
        match (
            data["pairing_url"].as_str(),
            data["pairing"]["environment_id"].as_str(),
            data["pairing"]["expires_at"].as_str(),
        ) {
            (Some(url), Some(environment), Some(_)) => Ok((url.to_owned(), environment.to_owned())),
            _ => Err(gateway_error("gateway.response_invalid")),
        }
    }

    /// Polls an Operation until it ends; returns it when it succeeded.
    async fn settle(&self, started: Value) -> Result<Value, GatewayError> {
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        let mut operation = started;
        loop {
            let (Some(id), Some(status)) = (
                operation_ref(&operation["id"]),
                operation["status"].as_str(),
            ) else {
                return Err(gateway_error("gateway.response_invalid"));
            };
            if status == "succeeded" {
                return Ok(operation);
            }
            if !matches!(status, "queued" | "running" | "waiting") {
                return Err(GatewayError {
                    code: operation["error_code"]
                        .as_str()
                        .unwrap_or("operation.failed")
                        .to_owned(),
                    details: json!({"operation_id": id}),
                });
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(GatewayError {
                    code: "operation.timeout".to_owned(),
                    details: json!({"operation_id": id}),
                });
            }
            let asked = operation["poll_after_seconds"]
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .map_or(Duration::ZERO, |s| {
                    Duration::from_secs_f64(s.min(MAX_POLL.as_secs_f64()))
                });
            let wait = asked.clamp(MIN_POLL, MAX_POLL).min(deadline - now);
            tokio::time::sleep(wait).await;
            operation = self
                .call(
                    "GET",
                    format!(
                        "/api/v1/operations/{}",
                        conn_support::ids::encode_component(&id)
                    ),
                )
                .await?;
        }
    }
}

/// An Operation's id: a UUID string, or a whole number from an older Gateway. Only digits,
/// ASCII letters and `-` are kept, so the id is safe in a path and in our own text.
fn operation_ref(id: &Value) -> Option<String> {
    match id {
        Value::Number(n) => n.as_u64().map(|n| n.to_string()),
        Value::String(s)
            if !s.is_empty()
                && s.len() <= 64
                && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') =>
        {
            Some(s.clone())
        }
        _ => None,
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

/// A Gateway failure in words an agent can act on: only codes and our own text, never the
/// Gateway's body (`gatewayFailure`).
fn gateway_failure(error: &GatewayError, environment_id: &str) -> OrbitLinkError {
    match error.code.as_str() {
        "peer.identity_unknown" | "node_access.required" => link_error(
            "node_access_required",
            format!(
                "This machine's Node may not pair with {environment_id}. Give it Node access to the Node that serves it, then try again."
            ),
        ),
        "conn.session_expired" => link_error(
            "session_expired",
            format!(
                "Orbit's session on {environment_id} expired. That server renews it when it registers again (on its next start); try again after that."
            ),
        ),
        "operation.timeout" => {
            let operation = operation_id(error);
            link_error(
                "pairing_pending",
                format!(
                    "Orbit is still minting the pairing for {environment_id} (Operation {operation}). No second pairing was started. Try again in a minute; that starts a new pairing."
                ),
            )
        }
        "gateway.unreachable" => link_error(
            "gateway_unreachable",
            "The Orbit Gateway did not answer. Check this machine's WireGuard link to Orbit.",
        ),
        _ => link_error(
            "pairing_failed",
            format!(
                "Orbit could not pair with {environment_id}. Check that the server runs and is registered with Orbit, then try again."
            ),
        ),
    }
}

/// A failed held-session read in words an agent can act on: only codes and our own text, never
/// the Gateway's body, its message or a bearer. Every end is terminal for this read; nothing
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
                "Orbit answered with a session on {environment_id} this version cannot use. Update Conn or the Orbit Gateway, then try again."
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
                "The Orbit Gateway did not answer. Check this machine's WireGuard link to Orbit."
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

/// Our words for a Gateway code we know. An unknown code is text from outside: it is never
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
                "The Orbit Gateway hands out sessions only for container Instances, and {environment_id} is a host server. Update the Orbit Gateway, then try again."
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

/// The Operation an error names: a UUID or a whole number, else `unknown`. Never other text
/// from outside.
fn operation_id(error: &GatewayError) -> String {
    operation_ref(&error.details["operation_id"]).unwrap_or_else(|| "unknown".to_owned())
}

/// The Orbit Gateway as this server's [`PeerLinks`] uses it.
#[derive(Debug)]
pub struct OrbitAccess {
    pub(crate) gateway: Gateway,
    /// Orbit is known to serve this server from the start: `ORBIT_GATEWAY_URL`, the state
    /// file `environment link-orbit` writes, managed provisioning, or a test. Otherwise Orbit
    /// counts once it has registered this server (a live "Orbit Gateway" session).
    pub(crate) configured: bool,
}

impl OrbitAccess {
    /// Orbit through `transport`, on from the start.
    pub fn with_transport(transport: Transport) -> Self {
        Self {
            gateway: Gateway::new(transport),
            configured: true,
        }
    }

    /// The Gateway of the server in `state_dir`. A managed target keeps its provisioned
    /// address and trusts only its lab CA, whatever else is set; it fails closed when that
    /// client cannot be built. Otherwise the override, else the address
    /// `environment link-orbit` saved, else `https://gateway.orbit`. Each must be https (plain
    /// http only to this machine). Blocking: it reads a state file.
    pub fn for_server(
        state_dir: &Path,
        managed: Option<(String, Vec<u8>)>,
    ) -> Result<Self, String> {
        if let Some((url, ca_pem)) = managed {
            let client = http_client::client_with_certs_only(
                &ca_pem,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS),
            )
            .map_err(|e| format!("the managed Orbit CA: {e}"))?;
            return Ok(Self {
                gateway: Gateway::new(held_transport(&url, Some(client))?),
                configured: true,
            });
        }
        let configured = crate::thread_push::configured_gateway(state_dir);
        let url = configured
            .clone()
            .unwrap_or_else(|| DEFAULT_GATEWAY_URL.to_owned());
        Ok(Self {
            gateway: Gateway::new(held_transport(&url, None)?),
            configured: configured.is_some(),
        })
    }
}

/// `linkFailure`: a refusal from the link itself.
fn peer_failure(error: PeerLinkError) -> OrbitLinkError {
    match error.reason {
        "peer_disabled" => link_error(
            "target_links_off",
            "Linked environments is off on that server. Turn on linkedEnvironmentsEnabled in its settings (Settings → Labs), then try again.",
        ),
        "disabled" => link_error("links_off", error.message),
        // PeerLinks' own text: it names addresses and reasons, never the code.
        _ => link_error("link_failed", error.message),
    }
}

/// The one-time code in a `…/pair#token=<code>` link.
fn pairing_code(pairing_url: &str) -> Option<String> {
    let (before, fragment) = pairing_url.split_once('#')?;
    if !(before.starts_with("http://") || before.starts_with("https://")) {
        return None;
    }
    fragment
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "token")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|code| !code.is_empty())
}

/// `OrbitEnvironmentLink.link`: the link's `PeerLink` on success.
pub async fn link(
    links: &Arc<PeerLinks>,
    transport: Transport,
    environment_id: &str,
    access: &str,
) -> Result<Value, OrbitLinkError> {
    if !links.enabled() {
        return Err(link_error("links_off", conn_mcp::LINKS_OFF_HERE));
    }
    let gateway = Gateway { transport };
    let environments = gateway
        .environments()
        .await
        .map_err(|e| gateway_failure(&e, environment_id))?;
    let Some(environment) = environments
        .into_iter()
        .find(|e| e.environment_id == environment_id)
    else {
        return Err(link_error(
            "environment_not_found",
            format!(
                "Orbit lists no environment {environment_id}. Use an environmentId from conn_environment_links."
            ),
        ));
    };
    if environment.status == "session_expired" {
        return Err(gateway_failure(
            &gateway_error("conn.session_expired"),
            environment_id,
        ));
    }
    // One pairing per call: `pair` follows the Operation it starts and never starts another.
    let (pairing_url, paired) = gateway
        .pair(&environment.environment_id)
        .await
        .map_err(|e| gateway_failure(&e, environment_id))?;
    let code = pairing_code(&pairing_url).filter(|_| paired == environment.environment_id);
    let Some(code) = code else {
        return Err(link_error(
            "pairing_failed",
            "Orbit returned a pairing link this version cannot use. Update Orbit, then try again.",
        ));
    };
    // Only an address that proves to be this environment receives the code.
    links
        .link(LinkInput {
            url: environment.url,
            alternate_urls: None,
            pairing_code: code.clone(),
            access: access.to_owned(),
            expected_environment_id: Some(environment.environment_id),
            expected_label: Some(environment.label),
        })
        .await
        .map_err(|error| {
            // A peer's refusal may quote what it was sent: the code never leaves this process.
            let mut failure = peer_failure(error);
            failure.message = failure.message.replace(&code, "<pairing code>");
            failure
        })
}

/// The engine of a CLI run: links live in files, so the command needs no engine. A link never
/// records a card from the command line.
struct NoEngine;

impl conn_engine::Engine for NoEngine {
    fn dispatch(
        &self,
        _command: conn_contract::Command,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_contract::DispatchCommandResult,
            conn_engine::EngineError<conn_contract::DispatchCommandError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }

    fn subscribe_shell(
        &self,
        _input: conn_contract::SubscribeShellInput,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_engine::Subscription<
                conn_contract::ShellStreamItem,
                conn_contract::GetShellSnapshotError,
            >,
            conn_engine::EngineError<conn_contract::GetShellSnapshotError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }

    fn subscribe_thread(
        &self,
        _input: conn_contract::SubscribeThreadInput,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_engine::Subscription<
                conn_contract::ThreadStreamItem,
                conn_contract::GetThreadProjectionError,
            >,
            conn_engine::EngineError<conn_contract::GetThreadProjectionError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }
}

/// `t3 environment link-orbit`: links from the state folder, whether or not its server runs.
/// Runs directly inside the booted Laravel console command context.
pub async fn link_from_state_dir(
    state_dir: &std::path::Path,
    environment_id: &str,
    access: &str,
    gateway_url: &str,
) -> Result<Value, OrbitLinkError> {
    let environment = crate::environment::Environment::load(
        state_dir,
        None,
        state_dir.to_owned(),
        crate::restart::Restart::default(),
    )
    .map_err(|error| {
        link_error(
            "state_unreadable",
            format!("could not read {}: {error}", state_dir.display()),
        )
    })?;
    let links = PeerLinks::new(Arc::new(environment), Arc::new(NoEngine));
    link(&links, http_transport(gateway_url), environment_id, access).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_comes_from_the_fragment() {
        assert_eq!(
            pairing_code("https://h.test/pair#token=ABC"),
            Some("ABC".into())
        );
        assert_eq!(
            pairing_code("http://h.test/pair#x=1&token= C "),
            Some("C".into())
        );
        assert_eq!(pairing_code("https://h.test/pair?token=ABC"), None);
        assert_eq!(pairing_code("https://h.test/pair#token="), None);
        assert_eq!(pairing_code("pair#token=ABC"), None);
    }

    #[test]
    fn gateway_codes_become_link_codes() {
        let code = |c: &str| gateway_failure(&gateway_error(c), "env").code;
        assert_eq!(code("node_access.required"), "node_access_required");
        assert_eq!(code("peer.identity_unknown"), "node_access_required");
        assert_eq!(code("conn.session_expired"), "session_expired");
        assert_eq!(code("gateway.unreachable"), "gateway_unreachable");
        assert_eq!(code("conn.request_refused"), "pairing_failed");
        let pending = gateway_failure(
            &GatewayError {
                code: "operation.timeout".into(),
                details: json!({"operation_id": 7}),
            },
            "env",
        );
        assert_eq!(pending.code, "pairing_pending");
        assert!(pending.message.contains("Operation 7"));
    }

    /// A held session's bearer comes back from the Gateway: only https carries it, or plain
    /// http to this machine (for tests).
    #[test]
    fn held_sessions_come_only_over_protected_addresses() {
        for good in [
            "https://gateway.orbit",
            "https://gateway.orbit/",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(protected_gateway_url(good), "{good}");
            assert!(held_transport(good, None).is_ok(), "{good}");
        }
        for bad in [
            "http://gateway.orbit",
            "http://10.44.0.1",
            "http://192.168.1.5:8080",
            "ftp://gateway.orbit",
            "gateway.orbit",
            "https://",
        ] {
            assert!(!protected_gateway_url(bad), "{bad}");
            assert!(held_transport(bad, None).is_err(), "{bad}");
        }
    }

    /// A state file naming a plain-http Gateway turns Orbit off for peer links, never on.
    #[test]
    fn a_plain_http_gateway_is_refused() {
        let dir = std::env::temp_dir().join(format!("conn-orbit-http-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::thread_push::GATEWAY_FILE),
            "http://gateway.example\n",
        )
        .unwrap();
        let refused = OrbitAccess::for_server(&dir, None).unwrap_err();
        assert!(refused.contains("neither https"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A managed target keeps its provisioned Gateway and CA ahead of the state file, and a CA
    /// that cannot be read turns Orbit off rather than trusting the system's roots.
    #[test]
    fn a_managed_gateway_fails_closed_on_its_ca() {
        let dir =
            std::env::temp_dir().join(format!("conn-orbit-managed-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::thread_push::GATEWAY_FILE),
            "https://elsewhere.example\n",
        )
        .unwrap();
        let refused = OrbitAccess::for_server(
            &dir,
            Some((
                "https://gateway.orbit".into(),
                b"not a certificate".to_vec(),
            )),
        )
        .unwrap_err();
        assert!(refused.contains("managed Orbit CA"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_and_held_session_poll_the_core_operation_after_acceptance() {
        use laravel::http::client::{fake, response, sequence};

        const BASE: &str = "https://gateway.orbit";
        const PAIRINGS: &str = "https://gateway.orbit/api/v1/conn/environments/env-1/pairings";
        const SESSION: &str = "https://gateway.orbit/api/v1/conn/environments/env-1/session";
        const OPERATION: &str = "https://gateway.orbit/api/v1/operations/7";
        const HOLD: &str =
            "https://gateway.orbit/api/v1/operations/0193f1c2-7d3a-7c4e-9a51-1f2e3d4c5b6a";
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let expires_at = "2026-12-10T00:00:00Z";
            let http = fake()
                .with(
                    PAIRINGS,
                    response()
                        .status(202)
                        .json(json!({"data": {"id": 7, "status": "queued"}})),
                )
                .with(
                    &format!("{PAIRINGS}/9"),
                    json!({"data": {
                        "pairing_url": "https://box.orbit/pair#token=test",
                        "pairing": {"environment_id": "env-1", "expires_at": expires_at}
                    }}),
                )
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
                .with(
                    OPERATION,
                    json!({"data": {
                        "id": 7, "status": "succeeded", "result": {"pairing_id": 9}
                    }}),
                )
                .with(HOLD, succeeded(HOLD_ID))
                .prevent_stray_requests();

            Gateway::new(http_transport(BASE))
                .pair("env-1")
                .await
                .unwrap();
            Gateway::new(held_transport(BASE, None).unwrap())
                .held_session("env-1", None)
                .await
                .unwrap();
            let requests = http.sent();
            let routes: Vec<_> = requests
                .iter()
                .map(|r| (r.method().as_str(), r.url()))
                .collect();
            assert_eq!(
                routes,
                [
                    ("POST", PAIRINGS),
                    ("GET", OPERATION),
                    ("GET", &format!("{PAIRINGS}/9")),
                    ("GET", SESSION),
                    ("GET", HOLD),
                    ("GET", SESSION),
                ]
            );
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
                        "gateway.orbit/api/v1/nodes",
                        json!({"data": [{"environment_id": "env-1", "label": "Box", "url": "https://box.orbit", "status": "registered"}]}),
                    )
                    .prevent_stray_requests();
                let transport = http_transport("https://gateway.orbit/");
                let answer = transport("GET", "/api/v1/nodes".to_owned())
                    .await
                    .expect("faked transport call");
                http.assert_sent(|request| {
                    request.url() == "https://gateway.orbit/api/v1/nodes"
                        && request.has_header("accept", "application/json")
                });
                answer
            })
            .await;
        assert_eq!(status, 200, "gateway status");
        let parsed: Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(parsed["data"][0]["environment_id"], "env-1");
    }

    /// A Gateway that answers each path from `answer`, recording the paths asked.
    fn canned(
        answer: impl Fn(&str) -> (u16, Value) + Send + Sync + 'static,
    ) -> (Gateway, Arc<std::sync::Mutex<Vec<String>>>) {
        let asked: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let seen = asked.clone();
        let answer = Arc::new(answer);
        let transport: Transport = Arc::new(move |_method, path| {
            seen.lock().unwrap().push(path.clone());
            let (status, body) = answer(&path);
            Box::pin(async move { Ok((status, body.to_string())) })
        });
        (Gateway::new(transport), asked)
    }

    fn session(expires_at: Value) -> Value {
        json!({"data": {"environment_id": "env-1", "url": "http://10.44.0.7:3800",
            "token_type": "Bearer", "access_token": "test", "expires_at": expires_at}})
    }

    /// Orbit 0.1.0 hands out held sessions with `"expires_at": null`: one without an end.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_may_have_no_end() {
        let (gateway, _) = canned(|_| (200, session(Value::Null)));
        let held = gateway.held_session("env-1", None).await.unwrap();
        assert_eq!(held.expires_at_ms, NO_EXPIRY_MS);
        assert_eq!(held.url, "http://10.44.0.7:3800");
        assert_eq!(
            conn_support::time::iso_from_ms(held.expires_at_ms),
            "+275760-09-13T00:00:00.000Z"
        );

        let (gateway, _) = canned(|_| (200, session(json!("2099-01-01T00:00:00.000Z"))));
        let held = gateway.held_session("env-1", None).await.unwrap();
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
            let (gateway, _) = canned(move |_| (200, session(odd.clone())));
            let error = gateway.held_session("env-1", None).await.unwrap_err();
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
        let (gateway, asked) = canned(|path| match path {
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
        let environments = gateway.environments().await.unwrap();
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
        let (gateway, _) = canned(|_| (200, json!({"data": [], "meta": {"next_cursor": "a"}})));
        let error = gateway.environments().await.unwrap_err();
        assert_eq!(error.code, "gateway.response_invalid");
    }

    // ---- The held-session read on the shared policy, on a paused clock ----

    use conn_gateway_api::held_session::{Malformed, OperationId};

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

    /// A `conn.session_hold` Operation as the deployed Gateway sends it: every field of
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

    /// One scripted Gateway answer: a status and body, a transport failure, or no answer.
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

    /// A Gateway that answers from `script` in order, each answer for the path it names. A
    /// request the script does not expect fails the test.
    fn scripted(script: Vec<(String, Reply)>) -> (Gateway, Seen) {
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

    /// A Gateway that answers each request with `answer(path, n)`, `n` counting requests.
    fn dynamic(answer: impl Fn(&str, usize) -> Reply + Send + Sync + 'static) -> (Gateway, Seen) {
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
        (Gateway::new(transport), seen)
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
        let (gateway, seen) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, held_answer("env-1", "held-1", Value::Null)),
        )]);
        let held = gateway.held_session("env-1", None).await.unwrap();
        assert_eq!(held.url, "http://10.44.0.7:3800");
        assert_eq!(held.token, Secret::new("held-1"));
        assert_eq!(held.expires_at_ms, NO_EXPIRY_MS);
        assert_eq!(times(&seen), [0]);
    }

    /// `202` starts a hold Operation: it is followed by its UUID at its `poll_after_seconds`,
    /// and on success the session is read again at once.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_pending_session_follows_its_operation_then_reads_again() {
        let (gateway, seen) = scripted(vec![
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
        let held = gateway.held_session("env-1", None).await.unwrap();
        assert_eq!(held.token, Secret::new("held-1"));
        assert_eq!(times(&seen), [0, 3, 4, 4]);
    }

    /// Only `409 conn.session_pending` is retried, every 2 seconds, and one 60-second deadline
    /// covers every read and wait: nothing resets it.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn session_pending_retries_until_one_overall_deadline() {
        let started = tokio::time::Instant::now();
        let (gateway, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let error = gateway.held_session("env-1", None).await.unwrap_err();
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
        let (gateway, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let error = gateway
            .held_session("env-1", Some(Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(error.timed_out());
        assert_eq!(times(&seen), [0, 2, 4]);
        assert!(started.elapsed() <= Duration::from_secs(5));

        // A longer limit than the policy's is cut to 60 s.
        let started = tokio::time::Instant::now();
        let (gateway, _) = dynamic(|_, _| Reply::Hang);
        let error = gateway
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
        let (gateway, _) = scripted(vec![
            (
                SESSION_PATH.into(),
                reply(
                    202,
                    hold_operation(HOLD_ID, HOLD_KIND, "running", Value::Null, Value::Null, 2),
                ),
            ),
            (op_path(HOLD_ID), Reply::Hang),
        ]);
        let error = gateway.held_session("env-1", None).await.unwrap_err();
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
        let (gateway, seen) = scripted(vec![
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
        let held = gateway.held_session("env-1", None).await.unwrap();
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
            let (gateway, _) = scripted(script);
            let error = gateway.held_session("env-1", None).await.unwrap_err();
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
            let (gateway, seen) = scripted(script);
            let error = gateway.held_session("env-1", None).await.unwrap_err();
            assert_eq!(hold_error(error.clone()), expected);
            assert_eq!(paths(&seen).len(), expected_requests, "{expected:?}");
            let failure = session_failure(&error, "env-1");
            assert_eq!(failure.reason, reason, "{expected:?}");
            assert!(failure.message.contains(words), "{}", failure.message);
            assert!(!failure.message.contains("weird"), "{}", failure.message);
            assert_clean(&error);
        }
    }

    /// The status is the Gateway's own: a held session's body under another status is never
    /// taken as a session, and a refusal's body under 200 is not a refusal.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_status_decides_before_the_body() {
        for status in [201, 204, 401, 500, 503] {
            let (gateway, _) = scripted(vec![(
                SESSION_PATH.into(),
                reply(status, held_answer("env-1", CANARY, Value::Null)),
            )]);
            let error = gateway.held_session("env-1", None).await.unwrap_err();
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
        let (gateway, _) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, refusal(held_session::SESSION_PENDING)),
        )]);
        let error = gateway.held_session("env-1", None).await.unwrap_err();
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
            let (gateway, _) = scripted(vec![(SESSION_PATH.into(), answer)]);
            let error = gateway.held_session("env-1", None).await.unwrap_err();
            assert!(
                matches!(error, HeldReadError::Hold(HoldError::Malformed { .. })),
                "{error:?}"
            );
            assert_clean(&error);
            assert_eq!(session_failure(&error, "env-1").reason, "orbit");
        }
        // A transport failure keeps none of its text either.
        let (gateway, _) = scripted(vec![(SESSION_PATH.into(), Reply::Unreachable)]);
        let error = gateway.held_session("env-1", None).await.unwrap_err();
        assert_eq!(error, HeldReadError::Unreachable);
        assert_clean(&error);
        // A session's bearer never shows in `Debug`.
        let (gateway, _) = scripted(vec![(
            SESSION_PATH.into(),
            reply(200, held_answer("env-1", CANARY, Value::Null)),
        )]);
        let held = gateway.held_session("env-1", None).await.unwrap();
        assert!(!format!("{held:?}").contains(CANARY));
    }

    /// An environment id that cannot name one never reaches the Gateway.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn an_unusable_environment_id_is_not_sent() {
        let (gateway, seen) = scripted(vec![]);
        for id in ["", "a b", "a\nb"] {
            assert_eq!(
                gateway.held_session(id, None).await.unwrap_err(),
                HeldReadError::Target
            );
        }
        assert!(paths(&seen).is_empty());
        // A slash is percent-encoded into one path segment.
        let (gateway, seen) = scripted(vec![(
            "/api/v1/conn/environments/a%2Fb/session".into(),
            reply(404, refusal("resource.not_found")),
        )]);
        gateway.held_session("a/b", None).await.unwrap_err();
        assert_eq!(paths(&seen).len(), 1);
    }

    /// Dropping the read cancels it: nothing more is asked of the Gateway.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_dropped_read_asks_nothing_more() {
        let (gateway, seen) = dynamic(|_, _| reply(409, refusal(held_session::SESSION_PENDING)));
        let cut =
            tokio::time::timeout(Duration::from_secs(3), gateway.held_session("env-1", None)).await;
        assert!(cut.is_err(), "the read outlived its caller");
        let asked = paths(&seen).len();
        assert_eq!(asked, 2);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(paths(&seen).len(), asked, "a dropped read kept polling");
    }

    /// Manual pairing keeps its own Operation follower, unchanged: a UUID or whole-number id,
    /// nothing else in a path, and the id in the pending message.
    #[tokio::test(flavor = "current_thread")]
    async fn pairing_operations_keep_their_checks() {
        let (gateway, _) = canned(|_| (200, json!({"data": {"id": "a/b", "status": "running"}})));
        let error = gateway
            .settle(json!({"id": "a/b", "status": "running"}))
            .await
            .unwrap_err();
        assert_eq!(error.code, "gateway.response_invalid");
        for id in [json!(HOLD_ID), json!(7)] {
            let pending = gateway_failure(
                &GatewayError {
                    code: "operation.timeout".into(),
                    details: json!({"operation_id": id}),
                },
                "env-1",
            );
            assert_eq!(pending.code, "pairing_pending");
            assert!(
                pending.message.contains(&format!(
                    "Operation {}",
                    id.as_str().map_or(id.to_string(), str::to_owned)
                )),
                "{}",
                pending.message
            );
        }
    }
}

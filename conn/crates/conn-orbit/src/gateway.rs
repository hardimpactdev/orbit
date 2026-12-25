//! The Orbit Gateway call, with Conn's allowlist.
//!
//! Port of `apps/desktop/src/ipc/methods/orbitGateway.ts`. Conn runs this in the Electron main
//! process because the Gateway refuses requests that carry a page `Origin`, and only the main
//! process trusts the Orbit root CA from the keychain. Here it is a plain `reqwest` client backed
//! by `rustls-platform-verifier`, and it never sends `Origin`.
//!
//! Every Conn call goes below `/api/v1/conn`. A `root` call goes below `/api/v1`, and only the
//! exact calls in [`resolve_root_url`] may go that way.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt as _;
use url::Url;

/// The Hub every call goes to.
pub const DEFAULT_ORBIT_HUB_URL: &str = "https://hub.orbit";
/// The Hub's address before [`DEFAULT_ORBIT_HUB_URL`]. The Hub still answers there: hosted panels, older clients and
/// stored links use it.
pub const LEGACY_ORBIT_HUB_URL: &str = "https://gateway.orbit";
/// The settings that name another Hub, in the order they are read.
pub const HUB_URL_VARS: [&str; 2] = ["ORBIT_HUB_URL", "ORBIT_GATEWAY_URL"];
const CONN_PREFIX: &str = "/api/v1/conn";
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(15_000);
const MAX_BODY_LEN: usize = 2_000_000;

/// The message for a path outside the allowlist.
pub const PATH_NOT_ALLOWED: &str = "That Gateway path is not allowed.";
/// The message for a query outside the allowlist.
pub const QUERY_NOT_ALLOWED: &str = "That Gateway query is not allowed.";
/// The message for a call that ran past its time limit.
pub const TIMED_OUT: &str = "The Orbit Gateway did not answer in time.";
/// The message for a `task:create` call without a JSON object body.
pub const TASK_CREATE_BODY_REQUIRED: &str = "A task-create request needs a JSON object body.";
/// The message for an `annotation:reassign` call without a JSON object body.
pub const ANNOTATION_REASSIGN_BODY_REQUIRED: &str =
    "An annotation-reassign request needs a JSON object body.";

/// The message for a `node:settings` call that changes anything but the Mac switches.
pub const NODE_SWITCHES_BODY_REQUIRED: &str =
    "A node-settings request changes only a Mac's Screen and Simulators switches.";

/// The settings `node:settings` may change from Conn, each a boolean ([`is_node_switches`]).
const NODE_SWITCHES: &[&str] = &["remote_control", "devices", "devices_allow_agents"];

/// The HTTP methods the Gateway client may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GatewayMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl GatewayMethod {
    fn as_reqwest(self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

/// One Gateway call. Mirrors Conn's `OrbitGatewayRequest` IPC payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRequest {
    pub method: GatewayMethod,
    /// A path below `/api/v1/conn` (or below `/api/v1` when `root`), such as `/me`.
    pub path: String,
    /// A JSON body, already serialized.
    pub body: Option<String>,
    /// Checked against the allowlist; a path without an entry takes no query.
    pub query: BTreeMap<String, String>,
    /// A longer limit for a call the Gateway answers slowly (1–120 s).
    pub timeout: Option<Duration>,
    /// Sent as `Idempotency-Key`.
    pub idempotency_key: Option<String>,
    /// The path is below `/api/v1`; only the calls in [`resolve_root_url`] go out this way.
    pub root: bool,
}

impl GatewayRequest {
    /// A `GET` below `/api/v1/conn`.
    pub fn get(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Get, path)
    }

    /// A `POST` below `/api/v1/conn`.
    pub fn post(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Post, path)
    }

    /// A `PUT` below `/api/v1/conn`.
    pub fn put(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Put, path)
    }

    /// A `PATCH` below `/api/v1/conn`.
    pub fn patch(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Patch, path)
    }

    /// Constructs a DELETE request. Omega currently exposes no allowed DELETE calls.
    pub fn delete(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Delete, path)
    }

    fn with_method(method: GatewayMethod, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            body: None,
            query: BTreeMap::new(),
            timeout: None,
            idempotency_key: None,
            root: false,
        }
    }

    /// Attaches a serialized JSON request body.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// The same request with one query parameter added.
    #[must_use]
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.insert(key.into(), value.into());
        self
    }

    /// Sets a custom request timeout (must be between 1 and 120 seconds).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Attaches an `Idempotency-Key` header.
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// The same request, sent below `/api/v1` instead of `/api/v1/conn`.
    #[must_use]
    pub fn at_root(mut self) -> Self {
        self.root = true;
        self
    }
}

/// The request for an operation defined in Rust (`conn_hub_api::contract`): its method, and
/// its path with `values` filled in, below `/api/v1/conn` or, for any other `/api/v1` path, at
/// the root. No body, query, header or timeout: the caller adds what it sends. The allowlist still
/// decides whether it goes out; a definition whose path falls outside it is refused here.
pub(crate) fn contract_request(
    operation: &conn_hub_api::contract::Operation,
    values: &[&str],
) -> Result<GatewayRequest, GatewayError> {
    use conn_hub_api::Method;
    let full =
        conn_hub_api::contract::path(operation, values).ok_or(GatewayError::PathNotAllowed)?;
    let method = match conn_hub_api::contract::method(operation) {
        Method::Get => GatewayMethod::Get,
        Method::Post => GatewayMethod::Post,
        Method::Put => GatewayMethod::Put,
        Method::Patch => GatewayMethod::Patch,
        Method::Delete => GatewayMethod::Delete,
    };
    let request = if let Some(path) = full
        .strip_prefix(CONN_PREFIX)
        .filter(|p| p.starts_with('/'))
    {
        GatewayRequest::with_method(method, path)
    } else if let Some(path) = full.strip_prefix("/api/v1").filter(|p| p.starts_with('/')) {
        GatewayRequest::with_method(method, path).at_root()
    } else {
        return Err(GatewayError::PathNotAllowed);
    };
    if !is_allowed_conn_method(&request) || has_unsafe_segment(&request.path) {
        return Err(GatewayError::PathNotAllowed);
    }
    Ok(request)
}

/// The Gateway's answer: any HTTP status, with the body as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayResponse {
    pub status: u16,
    pub body: String,
}

/// Why a call did not reach the Gateway or got no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    #[error("That Gateway path is not allowed.")]
    PathNotAllowed,
    #[error("That Gateway query is not allowed.")]
    QueryNotAllowed,
    /// The request itself is malformed (bad idempotency key, body too large, bad timeout).
    #[error("{0}")]
    InvalidRequest(String),
    #[error("The Orbit Gateway did not answer in time.")]
    Timeout,
    /// Any other network failure, with the client's message.
    #[error("{0}")]
    Network(String),
}

/// A boxed, sendable future, so transports can be trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Anything that answers Gateway requests: the live Gateway or the offline fixtures.
pub trait GatewayTransport: Send + Sync {
    fn send(&self, request: GatewayRequest)
    -> BoxFuture<'_, Result<GatewayResponse, GatewayError>>;

    /// The Hub the last verified connection reached: the Gateway origin and its Fleet Root CA's
    /// key identifier ([`crate::hub_identity`]). `None` until a TLS chain the platform trusted
    /// named one, and always for a transport that cannot tell.
    fn hub_identity(&self) -> Option<String> {
        None
    }
}

impl<T: GatewayTransport + ?Sized> GatewayTransport for Arc<T> {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        (**self).send(request)
    }

    fn hub_identity(&self) -> Option<String> {
        (**self).hub_identity()
    }
}

/// Builds a `rustls::ClientConfig` backed by `rustls-platform-verifier` and `ring`.
///
/// Why `rustls-platform-verifier` instead of `rustls-tls-native-roots` (`rustls-native-certs`):
/// - `rustls-native-certs` 0.8 only queries Apple's keychain under `#[cfg(target_os = "macos")]`.
///   On `target_os = "ios"` it falls through to `#[cfg(all(unix, not(target_os = "macos")))]`,
///   which runs `openssl-probe` against `/etc/ssl/certs` and never reads the iOS device trust
///   store — so Orbit's root CA (installed via iOS Configuration Profile + Certificate Trust
///   Settings) would be rejected on iOS.
/// - `rustls-platform-verifier` compiles its Apple verifier under `#[cfg(target_vendor = "apple")]`
///   (macOS, iOS, iPadOS, visionOS, tvOS) and delegates chain verification directly to Apple's
///   `Security.framework` (`SecPolicy::create_ssl` + `SecTrust::create_with_certificates` +
///   `SecTrustEvaluateWithError`), trusting both system roots and user-trusted CAs on macOS and
///   iOS without dumping raw certificates.
/// - Passing `rustls::crypto::ring::default_provider()` explicitly avoids panicking if an iOS
///   or UniFFI host has not installed a process-wide default `CryptoProvider`.
///
/// iOS deployment notes (not compile-verified on this macOS-only host):
/// - The iOS `.xcframework` link step must link `-framework Security -framework CoreFoundation`.
/// - On iOS devices, installing the Orbit root CA profile also requires enabling full trust in
///   Settings → General → About → Certificate Trust Settings.
pub fn platform_tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth())
}

/// [`http_tls_config`] whose platform verifier also records, in `seen`, the Fleet Root CA key
/// identifier of each chain it accepted ([`crate::hub_identity::RecordingVerifier`]).
fn recording_http_tls_config(
    seen: crate::hub_identity::HubIdentityCell,
) -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let platform = rustls_platform_verifier::Verifier::new(Arc::clone(&provider))?;
    let verifier = crate::hub_identity::RecordingVerifier::new(Arc::new(platform), seen);
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

pub(crate) fn http_tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let mut config = platform_tls_config()?;
    // Workspace `reqwest` enables HTTP/1.1 (`default-features = false`); advertise ALPN `http/1.1`
    // explicitly because `use_preconfigured_tls` bypasses reqwest's automatic ALPN setup.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The live Gateway over HTTPS, trusting the OS certificate verifier (macOS Keychain and iOS
/// device trust store via `rustls-platform-verifier`).
#[derive(Debug, Clone)]
pub struct OrbitGateway {
    http: reqwest::Client,
    base_url: Url,
    /// The Fleet Root CA key identifier of the last chain this client verified.
    hub: crate::hub_identity::HubIdentityCell,
}

impl OrbitGateway {
    /// Builds the client targeting [`DEFAULT_ORBIT_HUB_URL`]. Redirects are off, so no answer
    /// can lead a call off the allowlist.
    ///
    /// # Errors
    /// Returns [`GatewayError::Network`] if the platform TLS verifier or HTTP client fails to
    /// initialize.
    pub fn new() -> Result<Self, GatewayError> {
        Self::with_base_url(DEFAULT_ORBIT_HUB_URL)
    }

    /// Builds the client targeting a custom Orbit Gateway origin (`http://` or `https://`).
    ///
    /// # Errors
    /// Returns [`GatewayError::InvalidRequest`] if `base_url` is not a valid `http://` or
    /// `https://` URL with a host, or [`GatewayError::Network`] if the TLS/HTTP client fails to
    /// initialize.
    pub fn with_base_url(base_url: &str) -> Result<Self, GatewayError> {
        let parsed = parse_gateway_base_url(base_url)?;
        let hub = crate::hub_identity::HubIdentityCell::default();
        let tls = recording_http_tls_config(hub.clone())
            .map_err(|error| GatewayError::Network(error.to_string()))?;
        let mut builder = reqwest::Client::builder();
        if cfg!(target_os = "ios") {
            // Reuse connections within a fleet read, then release the idle sockets.
            builder = builder.pool_idle_timeout(Duration::from_secs(2));
        }
        let http = builder
            .use_preconfigured_tls(tls)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| GatewayError::Network(error.to_string()))?;
        Ok(Self {
            http,
            base_url: parsed,
            hub,
        })
    }

    /// The Hub this client's last verified connection reached ([`GatewayTransport::hub_identity`]).
    #[must_use]
    pub fn hub_identity(&self) -> Option<String> {
        let key = self.hub.get()?;
        let origin = self.base_url.as_str().trim_end_matches('/');
        Some(crate::hub_identity::current_scope(&format!(
            "{origin}#fleet-ca={key}"
        )))
    }

    /// Normalized base origin this Gateway client targets.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Sends one allowed call and returns any HTTP answer. Port of `send` in `orbitGateway.ts`.
    pub async fn send(&self, request: &GatewayRequest) -> Result<GatewayResponse, GatewayError> {
        let mut url = checked_url_with_base(&self.base_url, request)?;
        if !request.query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in &request.query {
                pairs.append_pair(key, value);
            }
        }
        let mut builder = self
            .http
            .request(request.method.as_reqwest(), url)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(request.timeout.unwrap_or(DEFAULT_TIMEOUT));
        if let Some(body) = &request.body {
            builder = builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone());
        }
        if let Some(key) = &request.idempotency_key {
            builder = builder.header("Idempotency-Key", key);
        }
        let response = builder.send().await.map_err(network_error)?;
        let status = response.status().as_u16();
        read_answer(status, response.text().await)
    }
}

/// The answer to one request. A non-2xx status is the Gateway's own answer, a denial or a
/// refusal included, so it stands even when its body can't be read (the body is then empty); only
/// a 2xx whose body didn't arrive is a network failure. Otherwise a 401/403/404 cut short would
/// read as "unreachable", and a saved session could stand in for an explicit denial.
fn read_answer(
    status: u16,
    body: Result<String, reqwest::Error>,
) -> Result<GatewayResponse, GatewayError> {
    match body {
        Ok(body) => Ok(GatewayResponse { status, body }),
        Err(_) if !(200..300).contains(&status) => Ok(GatewayResponse {
            status,
            body: String::new(),
        }),
        Err(error) => Err(network_error(error)),
    }
}

impl GatewayTransport for OrbitGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        Box::pin(async move { OrbitGateway::send(self, &request).await })
    }

    fn hub_identity(&self) -> Option<String> {
        OrbitGateway::hub_identity(self)
    }
}

fn network_error(error: reqwest::Error) -> GatewayError {
    if error.is_timeout() {
        GatewayError::Timeout
    } else {
        GatewayError::Network(error_chain(&error))
    }
}

/// An error with its causes, so a TLS or connection failure says what failed rather than only
/// "error sending request".
fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = cause.source();
    }
    message
}

fn parse_gateway_base_url(raw: &str) -> Result<Url, GatewayError> {
    let mut parsed = Url::parse(raw.trim()).map_err(|err| {
        GatewayError::InvalidRequest(format!("invalid Orbit Gateway URL `{raw}`: {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return Err(GatewayError::InvalidRequest(format!(
            "expected http:// or https:// Orbit Gateway URL with host, got `{raw}`"
        )));
    }
    parsed.set_path("");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed)
}

/// Validates the whole request against [`DEFAULT_ORBIT_HUB_URL`] and returns its URL.
pub fn checked_url(request: &GatewayRequest) -> Result<Url, GatewayError> {
    let base = gateway_base().ok_or(GatewayError::PathNotAllowed)?;
    checked_url_with_base(&base, request)
}

/// Validates the whole request (the IPC schema's rules, then the allowlist) against `base` and
/// returns its URL.
pub fn checked_url_with_base(base: &Url, request: &GatewayRequest) -> Result<Url, GatewayError> {
    if !is_request_path(&request.path) || !is_allowed_conn_method(request) {
        return Err(GatewayError::PathNotAllowed);
    }
    if let Some(body) = &request.body
        && body.len() > MAX_BODY_LEN
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway request body is too large.".to_owned(),
        ));
    }
    if let Some(timeout) = request.timeout
        && !(Duration::from_millis(1_000)..=Duration::from_millis(120_000)).contains(&timeout)
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway request timeout must be 1 to 120 seconds.".to_owned(),
        ));
    }
    if let Some(key) = &request.idempotency_key
        && !is_idempotency_key(key)
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway idempotency key is not valid.".to_owned(),
        ));
    }
    if !is_allowed_conn_query(request) {
        return Err(GatewayError::QueryNotAllowed);
    }
    if is_task_create(request) && !is_json_object(request.body.as_deref()) {
        return Err(GatewayError::InvalidRequest(
            TASK_CREATE_BODY_REQUIRED.to_owned(),
        ));
    }
    if is_annotation_reassign(request) && !is_json_object(request.body.as_deref()) {
        return Err(GatewayError::InvalidRequest(
            ANNOTATION_REASSIGN_BODY_REQUIRED.to_owned(),
        ));
    }
    if is_node_settings(request) && !is_node_switches(request.body.as_deref()) {
        return Err(GatewayError::InvalidRequest(
            NODE_SWITCHES_BODY_REQUIRED.to_owned(),
        ));
    }
    let url = if request.root {
        resolve_root_url_with_base(base, request)
    } else {
        resolve_conn_url_with_base(base, &request.path)
    };
    url.ok_or(GatewayError::PathNotAllowed)
}

/// `task:create`, `POST /api/v1/tasks`: the only task write below `/api/v1` ([`is_root_call`]).
fn is_task_create(request: &GatewayRequest) -> bool {
    request.root && request.method == GatewayMethod::Post && request.path == "/tasks"
}

/// `annotation:reassign`, `POST /api/v1/annotations/{id}/reassign`: the only annotation write
/// below `/api/v1` ([`is_root_call`]), from the Mac's Move to… in `annotations.rs`.
fn is_annotation_reassign(request: &GatewayRequest) -> bool {
    request.root
        && request.method == GatewayMethod::Post
        && matches!(segments(&request.path).as_deref(), Some(["annotations", id, "reassign"]) if is_orbit_id(id))
}

/// `node:settings`, `PATCH /api/v1/nodes/{node}/settings`: the only node write below `/api/v1`
/// ([`is_root_call`]), from `fleet.rs`.
fn is_node_settings(request: &GatewayRequest) -> bool {
    request.root
        && request.method == GatewayMethod::Patch
        && matches!(segments(&request.path).as_deref(), Some(["nodes", node, "settings"]) if is_node_name(node))
}

/// A JSON object of one or more [`NODE_SWITCHES`], each on or off. No other role setting goes out.
fn is_node_switches(body: Option<&str>) -> bool {
    body.and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .is_some_and(|switches| {
            !switches.is_empty()
                && switches
                    .iter()
                    .all(|(key, on)| NODE_SWITCHES.contains(&key.as_str()) && on.is_boolean())
        })
}

/// A body that is one JSON object. `task:create` reads its members; the Hub checks them.
fn is_json_object(body: Option<&str>) -> bool {
    body.and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .is_some_and(|value| value.is_object())
}

/// Checks the method and path against the appropriate Omega API namespace.
#[must_use]
pub fn is_allowed_conn_method(request: &GatewayRequest) -> bool {
    if request.root {
        return is_root_call(request.method, &request.path);
    }
    use GatewayMethod::*;
    matches!(
        (request.method, segments(&request.path).as_deref()),
        (Get, Some(["me" | "profiles"]))
            | (Put, Some(["me", "profile"]))
            | (Post, Some(["profiles"]))
    ) || match (request.method, segments(&request.path).as_deref()) {
        (Get | Patch, Some(["profiles", id, "settings"])) => is_orbit_id(id),
        (Get, Some(["environments", id, "session"])) => is_key(id),
        _ => false,
    }
}

/// `^\/[A-Za-z0-9/_.%-]{0,512}$`
fn is_request_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    rest.len() <= 512
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'%' | b'-'))
}

/// `^[A-Za-z0-9:._-]{1,128}$`
fn is_idempotency_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
}

/// `decodeURIComponent`: `None` for a malformed escape or bytes that are not UTF-8.
fn decode_uri_component(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// True when a path segment is `.` or `..` (also percent-encoded), or holds an encoded slash.
pub fn has_unsafe_segment(path: &str) -> bool {
    path.split('/')
        .any(|segment| match decode_uri_component(segment) {
            None => true,
            Some(decoded) => {
                decoded == "." || decoded == ".." || decoded.contains('/') || decoded.contains('\\')
            }
        })
}

/// The origin of the Hub this process's environment names ([`HUB_URL_VARS`]); `None` means
/// [`DEFAULT_ORBIT_HUB_URL`]. A page can't read the environment, so the panel host passes this
/// on with the bridge.
#[must_use]
pub fn configured_hub_origin() -> Option<String> {
    hub_origin_from(|name| std::env::var(name).ok())
}

/// [`configured_hub_origin`] with `read` in place of the environment. As the Conn Server does, a
/// value that is no http(s) address counts as unset.
pub fn hub_origin_from(read: impl Fn(&str) -> Option<String>) -> Option<String> {
    HUB_URL_VARS.iter().find_map(|name| {
        let url = parse_gateway_base_url(&read(name)?).ok()?;
        Some(url.origin().ascii_serialization())
    })
}

fn gateway_base() -> Option<Url> {
    Url::parse(DEFAULT_ORBIT_HUB_URL).ok()
}

/// The Gateway URL for a Conn path, or `None` when the path would leave `/api/v1/conn`.
pub fn resolve_conn_url(path: &str) -> Option<Url> {
    resolve_conn_url_with_base(&gateway_base()?, path)
}

/// The Gateway URL for a Conn path under `base`, or `None` when the path would leave `/api/v1/conn`.
pub fn resolve_conn_url_with_base(base: &Url, path: &str) -> Option<Url> {
    if !is_request_path(path)
        || has_unsafe_segment(path)
        || ![
            GatewayMethod::Get,
            GatewayMethod::Post,
            GatewayMethod::Put,
            GatewayMethod::Patch,
        ]
        .into_iter()
        .any(|method| is_allowed_conn_method(&GatewayRequest::with_method(method, path)))
    {
        return None;
    }
    let origin = base.origin().ascii_serialization();
    let url = Url::parse(&format!("{origin}{CONN_PREFIX}{path}")).ok()?;
    let inside = url.path() == CONN_PREFIX || url.path().starts_with(&format!("{CONN_PREFIX}/"));
    (inside && url.origin() == base.origin()).then_some(url)
}

/// Positive numeric Orbit resource ID.
pub(crate) fn is_orbit_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes[0] != b'0'
        && bytes.iter().all(u8::is_ascii_digit)
        && value.parse::<i64>().is_ok()
}

/// Splits `path` into segments after the leading slash.
fn segments(path: &str) -> Option<Vec<&str>> {
    path.strip_prefix('/').map(|rest| rest.split('/').collect())
}

/// `task:insights`' query: one of the periods the Gateway reports, and optionally one Project. The native board offers
/// fewer ([`super::tasks::InsightsPeriod`]).
fn is_task_insights_query(query: &BTreeMap<String, String>) -> bool {
    query.iter().all(|(key, value)| match key.as_str() {
        "period" => value
            .parse::<conn_hub_api::types::TaskInsightsPeriod>()
            .is_ok(),
        "project_id" => is_orbit_id(value),
        _ => false,
    })
}

/// `task:history`'s query: one attempt ID, a page size of 1 to 20 and Hub's opaque cursor, which
/// is the hex of an attempt ID's digits (`meta.next_cursor`).
fn is_task_history_query(query: &BTreeMap<String, String>) -> bool {
    query.iter().all(|(key, value)| match key.as_str() {
        "attempt" => is_orbit_id(value),
        "limit" => {
            value.bytes().all(|b| b.is_ascii_digit())
                && value.parse::<u8>().is_ok_and(|n| (1..=20).contains(&n))
        }
        "cursor" => {
            (2..=64).contains(&value.len())
                && value.len() % 2 == 0
                && value.bytes().all(|b| b.is_ascii_hexdigit())
        }
        _ => false,
    })
}

pub(crate) fn is_node_name(value: &str) -> bool {
    value.len() <= 63 && is_key(value)
}

fn is_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_operation_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, b)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// The exact calls below `/api/v1`.
fn is_root_call(method: GatewayMethod, path: &str) -> bool {
    use GatewayMethod::*;
    match (method, segments(path).as_deref()) {
        (
            Get,
            Some(["projects" | "nodes" | "instances" | "tasks" | "task-insights" | "realtime"]),
        )
        | (Get, Some(["project-sync"]))
        | (Get, Some(["pull-requests"]))
        | (Get, Some(["pull-requests", "lookup"]))
        | (Get, Some(["github", "oauth", "status"]))
        | (Post, Some(["instances"]))
        // `task:create`, for a Backlog draft and Save and start in `submission.rs`. Its body must
        // be a JSON object, checked by `checked_url_with_base`; no other task write goes out this way.
        | (Post, Some(["tasks"]))
        | (Post, Some(["realtime", "auth"]))
        | (Post, Some(["pull-requests", "refresh"]))
        | (Post, Some(["github", "oauth", "start"]))
        | (Delete, Some(["github", "oauth"]))
        | (Put | Delete, Some(["github", "personal-auth"])) => true,
        (Get, Some(["tasks", id])) | (Post, Some(["instances", id, "wake"]))
        | (Post, Some(["instances", id, "remote-control", "token"])) => is_orbit_id(id),
        // The device token takes exactly one `scope`, checked by `toolbar_query`; the switches'
        // body is checked by `checked_url_with_base`. No other node write goes out this way.
        (Post, Some(["nodes", node, "remote-control" | "devices", "token"]))
        | (Patch, Some(["nodes", node, "settings"])) => is_node_name(node),
        // Hub's passive task-agent reads, `task:agent:list` and `task:history`, for the Hub-first
        // agent link resolver in `agent_links.rs`. Neither wakes an Instance or opens a Station.
        (Get, Some(["tasks", id, "agents" | "history"])) => is_orbit_id(id),
        // The Mac web toolbar's Orbit controls, loaded on demand: `conn-web-toolbar/src/orbit.rs`.
        // `resolve` takes exactly one `domain`, checked by `toolbar_query`. The Instance reads
        // are `GET` only and stay apart from `POST instances/{id}/wake`.
        (Get, Some(["instances", "resolve"])) | (Get, Some(["processes"])) => true,
        (Get, Some(["processes", id, "logs"]))
        | (Post, Some(["processes", id, "start" | "stop" | "restart"]))
        | (Get, Some(["instances", id, "dependencies"]))
        | (Get, Some(["instances", id, "logs"])) => is_orbit_id(id),
        // Read-only Orbit Project documents, for the Files viewer in `documents.rs`.
        (Get, Some(["projects", project, "documents", entry]))
        | (Get, Some(["projects", project, "documents", entry, "content"]))
        | (Get, Some(["projects", project, "documents", entry, "download"])) => {
            is_key(project) && is_orbit_id(entry)
        }
        (Get, Some(["pull-requests", project, number]))
        | (Post, Some(["pull-requests", project, number, "actions"]))
        | (Post, Some(["pull-requests", project, number, "comment"]))
        | (Post, Some(["pull-requests", project, number, "review"]))
        | (Post, Some(["pull-requests", project, number, "reply"]))
        | (Post, Some(["pull-requests", project, number, "resolution"]))
        | (Post, Some(["pull-requests", project, number, "reaction"]))
        | (Post, Some(["pull-requests", project, number, "edit"])) => {
            is_key(project) && is_orbit_id(number)
        }
        (Get, Some(["operations", id])) => is_operation_id(id),
        // `annotation:reassign`, the Mac's Move to… of a Hub-backed pin, in `annotations.rs`. Its
        // body must be a JSON object, checked by `checked_url_with_base`; no other annotation
        // route goes out this way.
        (Post, Some(["annotations", id, "reassign"])) => is_orbit_id(id),
        // The Hub Project icon edit, `write_project_icon` in `projects.rs`. `PATCH` of one Project
        // only: no other method or deeper path below a Project goes out this way.
        (Patch, Some(["projects", project])) => is_key(project),
        _ => false,
    }
}

/// The Gateway URL of an allowed call below `/api/v1`.
pub fn resolve_root_url(request: &GatewayRequest) -> Option<Url> {
    resolve_root_url_with_base(&gateway_base()?, request)
}

/// The Gateway URL of an allowed call below `/api/v1` under `base`.
pub fn resolve_root_url_with_base(base: &Url, request: &GatewayRequest) -> Option<Url> {
    if !is_root_call(request.method, &request.path) || !is_allowed_conn_query(request) {
        return None;
    }
    let origin = base.origin().ascii_serialization();
    Url::parse(&format!("{origin}/api/v1{}", request.path)).ok()
}

/// A host name `GET /api/v1/instances/resolve` accepts (`route:create`'s rule): two or more
/// labels of ASCII letters, digits and `-`, none empty or edged by `-`, at most 253 characters.
#[must_use]
pub fn is_resolvable_domain(value: &str) -> bool {
    let labels: Vec<&str> = value.split('.').collect();
    (1..=253).contains(&value.len())
        && labels.len() >= 2
        && labels.iter().all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// `?lines=` of a log tail: 1 to 1000, digits only.
fn is_log_lines(value: &str) -> bool {
    value.bytes().all(|b| b.is_ascii_digit())
        && value.parse::<u16>().is_ok_and(|n| (1..=1000).contains(&n))
}

/// The web toolbar's root reads and the device token take an exact query, required where the call needs one:
/// `Some(verdict)` for those paths, `None` for every other path.
fn toolbar_query(request: &GatewayRequest) -> Option<bool> {
    if !request.root {
        return None;
    }
    let query = &request.query;
    let only =
        |keys: &[&str]| query.len() == keys.len() && keys.iter().all(|k| query.contains_key(*k));
    let get = request.method == GatewayMethod::Get;
    match segments(&request.path).as_deref() {
        // `agent` is not Conn's to ask for: Hub keeps it for authenticated Instances.
        Some(["nodes", _, "devices", "token"]) => Some(
            only(&["scope"])
                && query
                    .get("scope")
                    .is_some_and(|scope| matches!(scope.as_str(), "read" | "operate")),
        ),
        Some(["instances", "resolve"]) => Some(
            get && only(&["domain"])
                && query.get("domain").is_some_and(|d| is_resolvable_domain(d)),
        ),
        Some(["processes"]) => Some(
            get && only(&["target_type", "target_id"])
                && query.get("target_type").is_some_and(|t| t == "instance")
                && query.get("target_id").is_some_and(|id| is_orbit_id(id)),
        ),
        Some(["processes", _, "logs"] | ["instances", _, "logs"]) => {
            Some(get && only(&["lines"]) && query.get("lines").is_some_and(|n| is_log_lines(n)))
        }
        _ => None,
    }
}

/// Checks the query for this Omega endpoint.
pub fn is_allowed_conn_query(request: &GatewayRequest) -> bool {
    if let Some(verdict) = toolbar_query(request) {
        return verdict;
    }
    if request.query.is_empty() {
        return true;
    }
    if !request.root || request.method != GatewayMethod::Get {
        return false;
    }
    if request.path == "/task-insights" {
        return is_task_insights_query(&request.query);
    }
    if let Some(["tasks", id, "history"]) = segments(&request.path).as_deref() {
        return is_orbit_id(id) && is_task_history_query(&request.query);
    }
    if matches!(
        segments(&request.path).as_deref(),
        Some(["pull-requests", project, number]) if is_key(project) && is_orbit_id(number)
    ) {
        return request.query.iter().all(|(key, value)| match key.as_str() {
            "view" => matches!(
                value.as_str(),
                "detail" | "activity" | "diff" | "file_contents"
            ),
            "commit" => (1..=128).contains(&value.len()) && !value.chars().any(char::is_control),
            "cursor" | "old_path" | "new_path" => {
                (1..=1024).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            "change_type" => {
                (1..=64).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            _ => false,
        });
    }
    request
        .query
        .iter()
        .all(|(key, value)| match (request.path.as_str(), key.as_str()) {
            ("/tasks", "view") => value == "summary",
            ("/tasks", "lane") => {
                !request.query.contains_key("status")
                    && matches!(
                        value.as_str(),
                        "backlog" | "todo" | "in_progress" | "done" | "open"
                    )
            }
            ("/tasks", "project_id") => is_orbit_id(value),
            ("/tasks", "needs_attention") => matches!(value.as_str(), "true" | "false"),
            ("/tasks", "status") => matches!(
                value.as_str(),
                "backlog"
                    | "todo"
                    | "running"
                    | "reviewing"
                    | "waiting_for_review"
                    | "completed"
                    | "failed"
                    | "cancelled"
            ),
            ("/pull-requests", "state") => {
                matches!(
                    value.as_str(),
                    "open" | "draft" | "closed" | "merged" | "all"
                )
            }
            ("/pull-requests", "project") => is_key(value),
            ("/pull-requests", "q") => {
                (1..=256).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            ("/pull-requests/lookup", "repository" | "host") => {
                (1..=256).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            ("/pull-requests/lookup", "number") => is_orbit_id(value),
            ("/tasks" | "/nodes" | "/instances" | "/projects" | "/pull-requests", "limit") => {
                value.parse::<u16>().is_ok_and(|n| (1..=200).contains(&n))
            }
            ("/tasks" | "/nodes" | "/instances" | "/projects" | "/pull-requests", "cursor") => {
                (1..=1024).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            ("/instances" | "/projects", "node") | ("/instances", "project") => is_key(value),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1
                .as_deref()
                .map(|layer| layer as &(dyn std::error::Error + 'static))
        }
    }

    #[test]
    fn task_list_filters_are_scoped_to_the_board() {
        let request = GatewayRequest::get("/tasks")
            .at_root()
            .with_query("view", "summary");
        for lane in ["backlog", "todo", "in_progress", "done", "open"] {
            assert!(
                is_allowed_conn_query(&request.clone().with_query("lane", lane)),
                "{lane}"
            );
        }
        assert!(
            !is_allowed_conn_query(&request.clone().with_query("lane", "unknown")),
            "invalid lane"
        );
        assert!(
            !is_allowed_conn_query(&request.clone().with_query("view", "unknown")),
            "invalid view"
        );
        assert!(
            !is_allowed_conn_query(
                &request
                    .with_query("lane", "open")
                    .with_query("status", "running")
            ),
            "mutually exclusive"
        );
    }

    #[tokio::test]
    async fn gateway_negotiates_and_decodes_gzip() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let gateway = OrbitGateway::with_base_url(&format!(
            "http://{}",
            listener.local_addr().expect("address")
        ))
        .expect("gateway");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut lines = BufReader::new(&mut socket).lines();
            let mut gzip = false;
            while let Some(line) = lines.next_line().await.expect("read") {
                if line.is_empty() {
                    break;
                }
                gzip |= line.to_ascii_lowercase().starts_with("accept-encoding:")
                    && line.contains("gzip");
            }
            assert!(gzip, "client negotiates gzip");
            let body = [
                31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 171, 86, 74, 73, 44, 73, 84, 178, 138, 142, 173,
                5, 0, 148, 100, 178, 94, 11, 0, 0, 0,
            ];
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.expect("head");
            socket.write_all(&body).await.expect("body");
        });
        let response = gateway
            .send(&GatewayRequest::get("/tasks").at_root())
            .await
            .expect("response");
        server.await.expect("serve");
        assert_eq!(response.body, r#"{"data":[]}"#);
    }

    /// Serves every request with `head` and then a body shorter than its `Content-Length`,
    /// closing the connection, so the client's body read fails.
    async fn cut_short(head: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                let reply = format!(
                    "{head}\r\nContent-Length: 400\r\nConnection: close\r\n\r\n{{\"error\""
                );
                let _ = tcp.write_all(reply.as_bytes()).await;
                let _ = tcp.shutdown().await;
            }
        });
        format!("http://{addr}")
    }

    /// A denial whose body is cut short is still the Gateway's denial, never "unreachable".
    #[tokio::test]
    async fn a_denial_whose_body_is_cut_short_keeps_its_status() {
        for (head, status) in [
            ("HTTP/1.1 401 Unauthorized", 401),
            ("HTTP/1.1 403 Forbidden", 403),
            ("HTTP/1.1 404 Not Found", 404),
            ("HTTP/1.1 503 Service Unavailable", 503),
        ] {
            let gateway = OrbitGateway::with_base_url(&cut_short(head).await).expect("gateway");
            let answer = gateway
                .send(&GatewayRequest::get("/me"))
                .await
                .unwrap_or_else(|err| panic!("{status}: the status stands, got {err:?}"));
            assert_eq!(answer.status, status);
            assert_eq!(answer.body, "", "{status}: the unread body is empty");
        }
    }

    /// A 2xx whose body didn't arrive is no answer: a network failure.
    #[tokio::test]
    async fn a_success_whose_body_is_cut_short_is_a_network_failure() {
        let gateway =
            OrbitGateway::with_base_url(&cut_short("HTTP/1.1 200 OK").await).expect("gateway");
        let err = gateway
            .send(&GatewayRequest::get("/me"))
            .await
            .expect_err("no complete answer");
        assert!(matches!(err, GatewayError::Network(_)), "{err:?}");
    }

    #[test]
    fn a_network_error_keeps_its_tls_cause() {
        let error = Layer(
            "error sending request for url (https://hub.orbit/api/v1/conn/me)",
            Some(Box::new(Layer(
                "client error (Connect)",
                Some(Box::new(Layer(
                    "invalid peer certificate: UnknownIssuer",
                    None,
                ))),
            ))),
        );
        assert_eq!(
            error_chain(&error),
            "error sending request for url (https://hub.orbit/api/v1/conn/me): client error \
             (Connect): invalid peer certificate: UnknownIssuer"
        );
    }

    #[test]
    fn permits_only_the_omega_methods_and_namespaces() {
        let operation = "/operations/9e0ca5d8-da15-4f2c-a30a-5e11629c94ec";
        for request in [
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("project_id", "7")
                .with_query("cursor", "4-_opaque"),
            GatewayRequest::get("/tasks/42").at_root(),
            GatewayRequest::get("/task-insights")
                .at_root()
                .with_query("period", "24h"),
            GatewayRequest::get("/nodes")
                .at_root()
                .with_query("limit", "200"),
            GatewayRequest::get("/instances")
                .at_root()
                .with_query("project", "conn"),
            GatewayRequest::post("/instances").at_root(),
            GatewayRequest::post("/tasks")
                .at_root()
                .with_body(r#"{"project_id":7,"title":"T","brief":"B"}"#),
            GatewayRequest::post("/instances/42/wake").at_root(),
            GatewayRequest::post("/instances/42/remote-control/token").at_root(),
            GatewayRequest::post("/nodes/mini/remote-control/token").at_root(),
            GatewayRequest::post("/nodes/mini/devices/token")
                .at_root()
                .with_query("scope", "operate"),
            GatewayRequest::patch("/nodes/mini/settings")
                .at_root()
                .with_body(r#"{"devices":true}"#),
            GatewayRequest::get("/projects").at_root(),
            GatewayRequest::get("/project-sync").at_root(),
            GatewayRequest::patch("/projects/orbit").at_root(),
            GatewayRequest::patch("/projects/conn_app-2").at_root(),
            GatewayRequest::get(operation).at_root(),
            GatewayRequest::get("/realtime").at_root(),
            GatewayRequest::post("/realtime/auth").at_root(),
            GatewayRequest::get("/pull-requests")
                .at_root()
                .with_query("state", "open")
                .with_query("project", "orbit")
                .with_query("limit", "50"),
            GatewayRequest::get("/pull-requests/lookup")
                .at_root()
                .with_query("repository", "hardimpactdev/orbit")
                .with_query("number", "399"),
            GatewayRequest::get("/pull-requests/orbit/399")
                .at_root()
                .with_query("view", "detail"),
            GatewayRequest::post("/pull-requests/refresh").at_root(),
            GatewayRequest::get("/github/oauth/status").at_root(),
            GatewayRequest::post("/github/oauth/start").at_root(),
            GatewayRequest::delete("/github/oauth").at_root(),
            GatewayRequest::put("/github/personal-auth").at_root(),
            GatewayRequest::delete("/github/personal-auth").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/actions").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/comment").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/review").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/reply").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/resolution").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/reaction").at_root(),
            GatewayRequest::post("/pull-requests/orbit/399/edit").at_root(),
            GatewayRequest::get("/me"),
            GatewayRequest::put("/me/profile"),
            GatewayRequest::get("/profiles"),
            GatewayRequest::post("/profiles"),
            GatewayRequest::get("/profiles/1/settings"),
            GatewayRequest::patch("/profiles/1/settings"),
            GatewayRequest::get("/environments/d0b0-1/session"),
        ] {
            let url = checked_url(&request).expect("allowed");
            let namespace = if request.root {
                "/api/v1"
            } else {
                "/api/v1/conn"
            };
            assert_eq!(url.path(), format!("{namespace}{}", request.path));
        }
        for request in [
            GatewayRequest::get("/tasks"),
            GatewayRequest::post("/tasks").with_body("{}"),
            GatewayRequest::put("/tasks").at_root().with_body("{}"),
            GatewayRequest::patch("/tasks").at_root().with_body("{}"),
            GatewayRequest::delete("/tasks").at_root(),
            GatewayRequest::post("/tasks/42").at_root().with_body("{}"),
            GatewayRequest::post("/tasks/42/start")
                .at_root()
                .with_body("{}"),
            GatewayRequest::post("/tasks/").at_root().with_body("{}"),
            GatewayRequest::post("/conn/tasks")
                .at_root()
                .with_body("{}"),
            GatewayRequest::post("/%2e%2e/tasks")
                .at_root()
                .with_body("{}"),
            GatewayRequest::get("/environments"),
            GatewayRequest::get("/projects/42/branches"),
            GatewayRequest::post("/project-sync").at_root(),
            GatewayRequest::put("/project-sync").at_root(),
            GatewayRequest::delete("/project-sync").at_root(),
            GatewayRequest::get("/project-sync"),
            GatewayRequest::get("/project-sync/1").at_root(),
            GatewayRequest::get("/projects/sync").at_root(),
            GatewayRequest::get("/projects/orbit").at_root(),
            GatewayRequest::post("/projects/orbit").at_root(),
            GatewayRequest::put("/projects/orbit").at_root(),
            GatewayRequest::delete("/projects/orbit").at_root(),
            GatewayRequest::patch("/projects").at_root(),
            GatewayRequest::patch("/projects/orbit"),
            GatewayRequest::patch("/projects/orbit/").at_root(),
            GatewayRequest::patch("/projects//orbit").at_root(),
            GatewayRequest::patch("/projects/orbit/processes").at_root(),
            GatewayRequest::patch("/projects/orbit/documents/341").at_root(),
            GatewayRequest::patch("/projects/%2e%2e").at_root(),
            GatewayRequest::patch("/projects/..").at_root(),
            GatewayRequest::patch("/projects/or.bit").at_root(),
            GatewayRequest::patch("/project-sync").at_root(),
            GatewayRequest::post("/environments/example/pairings"),
            GatewayRequest::get("/environments/%2f/session"),
            GatewayRequest::get("/environments/%2e%2e/session"),
            GatewayRequest::get("/environments/../session"),
            GatewayRequest::get("/environments//session"),
            GatewayRequest::get("/environments/example/session?x=1"),
            GatewayRequest::get("/%2e%2e/tasks").at_root(),
            GatewayRequest::get("//other-host/nodes").at_root(),
            GatewayRequest::get("/operations/42").at_root(),
            GatewayRequest::put("/profiles/1/settings"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        for request in [
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("instance", "1"),
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("limit", "201"),
            GatewayRequest::get("/task-insights")
                .at_root()
                .with_query("period", "all"),
            GatewayRequest::get("/profiles").with_query("token", "value"),
            GatewayRequest::get("/project-sync")
                .at_root()
                .with_query("limit", "200"),
            GatewayRequest::patch("/projects/orbit")
                .at_root()
                .with_query("expected_icon_revision", "3"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
    }

    #[test]
    fn task_insights_admits_every_gateway_period_and_nothing_else() {
        let insights = |period: &str| {
            GatewayRequest::get("/task-insights")
                .at_root()
                .with_query("period", period)
        };
        for period in ["1h", "3h", "6h", "12h", "24h", "7d", "30d"] {
            for request in [
                insights(period),
                insights(period).with_query("project_id", "7"),
            ] {
                assert!(checked_url(&request).is_ok(), "{request:?}");
            }
        }
        for request in [
            insights("2h"),
            insights("1H"),
            insights("60m"),
            insights(""),
            insights("1h").with_query("project_id", "0"),
            insights("1h").with_query("step", "5m"),
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("period", "1h"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
        // The native board keeps its own choices.
        assert_eq!(
            super::super::tasks::InsightsPeriod::ALL.map(|period| period.as_str()),
            ["24h", "7d", "30d"]
        );
    }

    #[test]
    fn admits_task_create_only_with_a_json_object_body() {
        let create = || GatewayRequest::post("/tasks").at_root();
        for body in [
            "{}",
            r#"{"project_id":7,"title":"T","brief":"B","start":true}"#,
        ] {
            let url = checked_url(&create().with_body(body)).expect("allowed");
            assert_eq!(url.as_str(), "https://hub.orbit/api/v1/tasks");
        }
        let refused = Err(GatewayError::InvalidRequest(
            TASK_CREATE_BODY_REQUIRED.to_owned(),
        ));
        assert_eq!(checked_url(&create()), refused);
        for body in [
            "", " ", "null", "[]", "[{}]", "\"x\"", "7", "true", "{", "{}x",
        ] {
            assert_eq!(checked_url(&create().with_body(body)), refused, "{body:?}");
        }
        // A query never rides along, and the other rules still apply first.
        assert_eq!(
            checked_url(&create().with_body("{}").with_query("start", "true")),
            Err(GatewayError::QueryNotAllowed)
        );
        assert!(matches!(
            checked_url(&create().with_body("{}").with_idempotency_key("bad key")),
            Err(GatewayError::InvalidRequest(message)) if message != TASK_CREATE_BODY_REQUIRED
        ));
        // Other routes keep their own body rules: a bodiless POST elsewhere is still allowed.
        assert!(checked_url(&GatewayRequest::post("/instances").at_root()).is_ok());
        assert!(
            checked_url(
                &GatewayRequest::post("/realtime/auth")
                    .at_root()
                    .with_body("[]")
            )
            .is_ok()
        );
    }

    #[test]
    fn admits_annotation_reassign_only_with_a_json_object_body() {
        let reassign = |path: &str| GatewayRequest::post(path).at_root();
        let body = r#"{"environment_id":"env","thread_id":"t","expected_revision":3,"to":{"environment_id":"env","thread_id":"u"}}"#;
        let url =
            checked_url(&reassign("/annotations/42/reassign").with_body(body)).expect("allowed");
        assert_eq!(
            url.as_str(),
            "https://hub.orbit/api/v1/annotations/42/reassign"
        );
        assert!(checked_url(&reassign("/annotations/42/reassign").with_body("{}")).is_ok());
        let refused = Err(GatewayError::InvalidRequest(
            ANNOTATION_REASSIGN_BODY_REQUIRED.to_owned(),
        ));
        assert_eq!(checked_url(&reassign("/annotations/42/reassign")), refused);
        for body in ["", "null", "[]", "[{}]", "\"x\"", "7", "true", "{", "{}x"] {
            assert_eq!(
                checked_url(&reassign("/annotations/42/reassign").with_body(body)),
                refused,
                "{body:?}"
            );
        }
        // Bad ids, other subpaths, other methods and the Conn namespace never go out.
        for request in [
            reassign("/annotations/0/reassign"),
            reassign("/annotations/042/reassign"),
            reassign("/annotations/-1/reassign"),
            reassign("/annotations/abc/reassign"),
            reassign("/annotations/99999999999999999999/reassign"),
            reassign("/annotations//reassign"),
            reassign("/annotations/42"),
            reassign("/annotations/42/claim"),
            reassign("/annotations/42/release"),
            reassign("/annotations/42/reassign/x"),
            reassign("/annotations"),
            reassign("/annotations/%2E%2E/reassign"),
            GatewayRequest::get("/annotations/42/reassign").at_root(),
            GatewayRequest::patch("/annotations/42/reassign").at_root(),
            GatewayRequest::delete("/annotations/42").at_root(),
            GatewayRequest::post("/annotations/42/reassign"),
        ] {
            assert_eq!(
                checked_url(&request.clone().with_body(body)),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        // A query never rides along.
        assert_eq!(
            checked_url(
                &reassign("/annotations/42/reassign")
                    .with_body(body)
                    .with_query("environment_id", "env")
            ),
            Err(GatewayError::QueryNotAllowed)
        );
    }

    #[test]
    fn admits_the_passive_task_agent_and_history_reads() {
        let history = |query: &[(&str, &str)]| {
            query.iter().fold(
                GatewayRequest::get("/tasks/42/history").at_root(),
                |request, (key, value)| request.with_query(*key, *value),
            )
        };
        for request in [
            GatewayRequest::get("/tasks/42/agents").at_root(),
            history(&[]),
            history(&[("attempt", "7")]),
            history(&[("limit", "20"), ("cursor", "3132")]),
            history(&[("attempt", "1"), ("limit", "1")]),
        ] {
            let url = checked_url(&request).unwrap_or_else(|e| panic!("{request:?}: {e}"));
            assert_eq!(url.path(), format!("/api/v1{}", request.path));
        }
        for request in [
            history(&[("attempt", "0")]),
            history(&[("attempt", "x")]),
            history(&[("limit", "0")]),
            history(&[("limit", "21")]),
            history(&[("limit", "+5")]),
            history(&[("cursor", "")]),
            history(&[("cursor", "313")]),
            history(&[("cursor", "zz")]),
            history(&[("cursor", "31\n")]),
            history(&[("wake", "1")]),
            history(&[("token", "secret")]),
            GatewayRequest::get("/tasks/42/agents")
                .at_root()
                .with_query("limit", "5"),
            GatewayRequest::get("/tasks/42")
                .at_root()
                .with_query("attempt", "1"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
        for request in [
            GatewayRequest::get("/tasks/42/agents"),
            GatewayRequest::get("/tasks/42/history"),
            GatewayRequest::post("/tasks/42/agents").at_root(),
            GatewayRequest::post("/tasks/42/history").at_root(),
            GatewayRequest::delete("/tasks/42/history").at_root(),
            GatewayRequest::get("/tasks/0/agents").at_root(),
            GatewayRequest::get("/tasks/x/history").at_root(),
            GatewayRequest::get("/tasks/42/agents/1").at_root(),
            GatewayRequest::get("/tasks/42/history/1").at_root(),
            GatewayRequest::get("/tasks/42/turns").at_root(),
            GatewayRequest::post("/tasks/42/archive").at_root(),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
    }

    #[test]
    fn admits_exactly_the_web_toolbars_orbit_calls() {
        let resolve = |query: &[(&str, &str)]| {
            query.iter().fold(
                GatewayRequest::get("/instances/resolve").at_root(),
                |request, (key, value)| request.with_query(*key, *value),
            )
        };
        for request in [
            resolve(&[("domain", "dlf.test")]),
            resolve(&[("domain", "a-b.c.dev")]),
            GatewayRequest::get("/processes")
                .at_root()
                .with_query("target_type", "instance")
                .with_query("target_id", "27"),
            GatewayRequest::get("/processes/4/logs")
                .at_root()
                .with_query("lines", "200"),
            GatewayRequest::post("/processes/4/start").at_root(),
            GatewayRequest::post("/processes/4/stop").at_root(),
            GatewayRequest::post("/processes/4/restart").at_root(),
            GatewayRequest::get("/instances/27/dependencies").at_root(),
            GatewayRequest::get("/instances/27/logs")
                .at_root()
                .with_query("lines", "1000"),
        ] {
            let url = checked_url(&request).unwrap_or_else(|e| panic!("{request:?}: {e}"));
            assert_eq!(url.path(), format!("/api/v1{}", request.path));
        }
        // The resolve query is exactly one valid `domain`.
        for request in [
            resolve(&[]),
            resolve(&[("domain", "")]),
            resolve(&[("domain", "localhost")]),
            resolve(&[("domain", "dlf.test:8080")]),
            resolve(&[("domain", "*.dlf.test")]),
            resolve(&[("domain", "-x.test")]),
            resolve(&[("domain", "a..test")]),
            resolve(&[("domain", "dlf.test"), ("limit", "1")]),
            resolve(&[("domain", "dlf.test"), ("wake", "1")]),
            resolve(&[("host", "dlf.test")]),
            GatewayRequest::get("/processes").at_root(),
            GatewayRequest::get("/processes")
                .at_root()
                .with_query("target_type", "node")
                .with_query("target_id", "1"),
            GatewayRequest::get("/processes")
                .at_root()
                .with_query("target_type", "instance")
                .with_query("target_id", "0"),
            GatewayRequest::get("/processes/4/logs").at_root(),
            GatewayRequest::get("/processes/4/logs")
                .at_root()
                .with_query("lines", "1001"),
            GatewayRequest::get("/processes/4/logs")
                .at_root()
                .with_query("lines", "200")
                .with_query("follow", "true"),
            GatewayRequest::get("/instances/27/logs")
                .at_root()
                .with_query("lines", "+5"),
            GatewayRequest::get("/instances/27/dependencies")
                .at_root()
                .with_query("lines", "5"),
            GatewayRequest::post("/processes/4/stop")
                .at_root()
                .with_query("force", "1"),
            GatewayRequest::post("/instances/42/wake")
                .at_root()
                .with_query("domain", "dlf.test"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
        // Methods and paths stay exact: the Instance reads are GET only, wake stays POST only,
        // and nothing else below `processes` or `instances/{id}` opens up.
        for request in [
            GatewayRequest::post("/instances/resolve")
                .at_root()
                .with_query("domain", "dlf.test"),
            GatewayRequest::get("/instances/resolve").with_query("domain", "dlf.test"),
            GatewayRequest::post("/processes").at_root(),
            GatewayRequest::get("/processes/4").at_root(),
            GatewayRequest::get("/processes/4/start").at_root(),
            GatewayRequest::post("/processes/4/kill").at_root(),
            GatewayRequest::post("/processes/0/stop").at_root(),
            GatewayRequest::post("/processes/x/stop").at_root(),
            GatewayRequest::post("/processes/4/logs").at_root(),
            GatewayRequest::post("/instances/27/dependencies").at_root(),
            GatewayRequest::post("/instances/27/logs").at_root(),
            GatewayRequest::get("/instances/27/wake").at_root(),
            GatewayRequest::get("/nodes/mini/remote-control/token").at_root(),
            GatewayRequest::post("/nodes/../remote-control/token").at_root(),
            GatewayRequest::post("/nodes/mini/remote-control/token"),
            GatewayRequest::get("/instances/27/remote-control/token").at_root(),
            GatewayRequest::post("/instances/0/remote-control/token").at_root(),
            GatewayRequest::post("/instances/27/remote-control/token"),
            GatewayRequest::get("/instances/27").at_root(),
            GatewayRequest::get("/instances/27/sleep").at_root(),
            GatewayRequest::post("/instances/27/sleep").at_root(),
            GatewayRequest::get("/instances/0/logs").at_root(),
            GatewayRequest::get("/instances/27/dependencies/x").at_root(),
            GatewayRequest::get("/processes/4/logs").with_query("lines", "5"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        assert!(checked_url(&GatewayRequest::post("/instances/27/wake").at_root()).is_ok());
    }

    #[test]
    fn contract_requests_follow_their_rust_definitions() {
        use conn_hub_api::contract::{conn_environment_session, conn_me, instance_wake};
        let wake = contract_request(&instance_wake::OPERATION, &["42"]).expect("wake");
        assert_eq!(wake, GatewayRequest::post("/instances/42/wake").at_root());
        assert_eq!(
            checked_url(&wake).expect("allowed").as_str(),
            "https://hub.orbit/api/v1/instances/42/wake"
        );
        let me = contract_request(&conn_me::OPERATION, &[]).expect("me");
        assert_eq!(me, GatewayRequest::get("/me"));
        assert_eq!(
            checked_url(&me).expect("allowed").as_str(),
            "https://hub.orbit/api/v1/conn/me"
        );
        let session = contract_request(&conn_environment_session::OPERATION, &["d0b0-1"]);
        assert_eq!(
            session,
            Ok(GatewayRequest::get("/environments/d0b0-1/session"))
        );
        // A value the allowlist refuses, or a wrong number of values, never becomes a request.
        for (operation, values) in [
            (&instance_wake::OPERATION, &["0"][..]),
            (&instance_wake::OPERATION, &["4 2"][..]),
            (&instance_wake::OPERATION, &[][..]),
            (&conn_me::OPERATION, &["x"][..]),
            (&conn_environment_session::OPERATION, &[".."][..]),
        ] {
            assert_eq!(
                contract_request(operation, values),
                Err(GatewayError::PathNotAllowed),
                "{} {values:?}",
                operation.name
            );
        }
    }

    #[test]
    fn the_hub_setting_wins_over_the_gateway_setting() {
        let origin = |set: &[(&str, &str)]| {
            hub_origin_from(|name| {
                set.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            })
        };
        let hub = ("ORBIT_HUB_URL", "https://Hub.example.com/");
        let gateway = ("ORBIT_GATEWAY_URL", " http://10.44.0.1:8080/x?y ");
        assert_eq!(origin(&[]), None);
        assert_eq!(
            origin(&[gateway, hub]).as_deref(),
            Some("https://hub.example.com")
        );
        assert_eq!(origin(&[gateway]).as_deref(), Some("http://10.44.0.1:8080"));
        assert_eq!(
            origin(&[("ORBIT_HUB_URL", "ftp://x"), gateway]).as_deref(),
            Some("http://10.44.0.1:8080")
        );
        assert_eq!(origin(&[("ORBIT_HUB_URL", " ")]), None);
    }

    #[test]
    fn initializes_platform_tls_and_keeps_a_custom_gateway_origin() {
        assert!(platform_tls_config().is_ok());
        let client = OrbitGateway::with_base_url("http://127.0.0.1:8080/path").unwrap();
        let url = checked_url_with_base(client.base_url(), &GatewayRequest::get("/me")).unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:8080/api/v1/conn/me");
    }

    #[test]
    fn devices_calls_are_exact_in_path_scope_and_body() {
        let token = |scope: &str| {
            GatewayRequest::post("/nodes/mini/devices/token")
                .at_root()
                .with_query("scope", scope)
        };
        for scope in ["read", "operate"] {
            assert_eq!(
                checked_url(&token(scope)).unwrap().path(),
                "/api/v1/nodes/mini/devices/token"
            );
        }
        for request in [
            token("agent"),
            token("control"),
            token("read").with_query("node", "studio"),
            GatewayRequest::post("/nodes/mini/devices/token").at_root(),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
        for request in [
            GatewayRequest::get("/nodes/mini/devices/token")
                .at_root()
                .with_query("scope", "read"),
            GatewayRequest::post("/nodes/mini/devices/proxy").at_root(),
            GatewayRequest::post("/nodes/mini/settings").at_root(),
            GatewayRequest::patch("/nodes/mini").at_root(),
            GatewayRequest::patch("/nodes/mini/roles").at_root(),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        let settings = |body: &str| {
            GatewayRequest::patch("/nodes/mini/settings")
                .at_root()
                .with_body(body)
        };
        for body in [
            r#"{"remote_control":false}"#,
            r#"{"devices":true,"devices_allow_agents":false}"#,
        ] {
            assert!(checked_url(&settings(body)).is_ok(), "{body}");
        }
        for body in [
            "",
            "{}",
            "[]",
            r#"{"devices":null}"#,
            r#"{"devices":true,"max_concurrent_vms":2}"#,
        ] {
            assert!(
                matches!(
                    checked_url(&settings(body)),
                    Err(GatewayError::InvalidRequest(_))
                ),
                "{body}"
            );
        }
    }
}

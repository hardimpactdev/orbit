//! HTTP API. Each resource family lives in its own module and adds its routes in `routes`.

pub(crate) mod activity;
pub(crate) mod audit;
mod clusters;
pub(crate) mod conn;
pub(crate) mod converge;
pub(crate) mod databases;
pub(crate) mod extensions;
mod firewall_rules;
mod gateway;
mod gateway_releases;
pub(crate) mod github;
mod github_token;
pub(crate) mod idempotency;
pub(crate) mod instances;
mod node_access;
mod node_settings;
pub(crate) mod nodes;
pub(crate) mod operations;
pub(crate) mod processes;
pub(crate) mod projects;
mod realtime;
pub(crate) mod routes;
pub(crate) mod schedules;
mod seed_archives;
mod tools;
pub(crate) mod vpn;
pub(crate) use node_settings::canonical_key as canonical_wireguard_key;
pub(crate) mod websockets;

#[cfg(test)]
mod conn_client_tests;
#[cfg(test)]
mod conn_profiles_tests;
#[cfg(test)]
mod conn_tests;
#[cfg(test)]
mod idempotency_tests;
#[cfg(test)]
mod node_access_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod route_publication_tests;
#[cfg(test)]
mod tasks_extension_tests;
#[cfg(test)]
pub(crate) mod tests;

use std::sync::OnceLock;

use axum::{
    Json,
    extract::rejection::{JsonRejection, QueryRejection},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{
    container::Inject,
    http::{Next, Request, middleware},
    routing::Router,
};
use serde_json::json;

use crate::AppState;

pub(crate) use orbit_extension::{Api, Operation};

const PREFIX: &str = "/api/v1";
static CATALOGUE: OnceLock<Vec<Operation>> = OnceLock::new();

/// The operations registered on the Gateway's HTTP router.
pub(crate) fn catalogue() -> &'static [Operation] {
    CATALOGUE.get().expect("the Gateway has registered its API")
}

/// Finds the operation for a matched route. Laravel also serves HEAD on GET routes.
pub(crate) fn operation(method: &Method, uri: &str) -> Option<&'static Operation> {
    let method = if *method == Method::HEAD {
        &Method::GET
    } else {
        method
    };
    catalogue()
        .iter()
        .find(|op| op.method == *method && op.path == uri)
}

/// Registers `/health`, the peer-authenticated API and MCP, and the GitHub App callbacks.
pub fn routes(route: &mut Router) {
    crate::model_forwarder::routes(route);
    let mut operations = Vec::new();
    let mut api = Api::new(route, &mut operations, "");
    api.get("gateway:health", "/health", async || {
        Json(crate::gateway_release::Health {
            status: "ok".into(),
            version: crate::gateway_release::VERSION.into(),
        })
    });
    api.http_only("gateway:health");
    // The GitHub callbacks verify their own state or webhook signature.
    route.prefix(PREFIX).group(|route| {
        github::public_routes(&mut Api::new(route, &mut operations, PREFIX));
    });
    route
        .prefix(PREFIX)
        .middleware(identify_caller)
        .middleware(audit::record_activity)
        .middleware(admit_caller)
        .middleware(idempotency::handle)
        .group(|route| {
            let route = &mut Api::new(route, &mut operations, PREFIX);
            activity::routes(route);
            clusters::routes(route);
            realtime::routes(route);
            gateway::routes(route);
            gateway_releases::routes(route);
            github::routes(route);
            github_token::routes(route);
            nodes::routes(route);
            node_access::routes(route);
            node_settings::routes(route);
            firewall_rules::routes(route);
            conn::routes(route);
            converge::routes(route);
            operations::routes(route);
            processes::routes(route);
            projects::routes(route);
            instances::routes(route);
            routes::routes(route);
            databases::routes(route);
            websockets::routes(route);
            schedules::routes(route);
            seed_archives::routes(route);
            tools::routes(route);
            vpn::routes(route);
            extensions::routes(route);
        });
    route
        .middleware(identify_caller)
        .middleware(admit_caller)
        // MCP dispatches the slow synchronous database reads in-process, so it needs their budget, not the default.
        .middleware(laravel::http::middleware::Timeout::after(
            crate::operations::DATABASE_READ_TIMEOUT + std::time::Duration::from_secs(10),
        ))
        .group(|route| {
            let mut api = Api::new(route, &mut operations, "");
            api.post("mcp:tools", "/mcp", crate::mcp::handle);
            api.http_only("mcp:tools");
        });
    // Each application registers the same routes. That includes all extensions, independent of their switches.
    let _ = CATALOGUE.set(operations);
}

/// Resolves only the socket peer. Forwarded client headers are outside the identity boundary.
#[middleware]
async fn identify_caller(mut request: Request, next: Next) -> laravel::http::Response {
    // Only the in-process MCP dispatcher can supply an authenticated Caller.
    if request.extension::<crate::access::Caller>().is_some() {
        return next.run(request).await;
    }
    let peer = request
        .extension::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip());
    if let Some(peer) = peer {
        match crate::access::wireguard_caller(peer).await {
            Ok(Some(caller)) => {
                request
                    .extensions_mut()
                    .insert(orbit_extension::Caller::from(&caller));
                request.extensions_mut().insert(caller);
            }
            Ok(None) => {}
            Err(err) => {
                return laravel::http::Response::from_http(ApiError::from(err).into_response());
            }
        }
    }
    next.run(request).await
}

#[middleware]
async fn admit_caller(
    state: Inject<AppState>,
    request: Request,
    next: Next,
) -> laravel::http::Response {
    match authorize_caller(&state, &request).await {
        Ok(()) => next.run(request).await,
        Err(err) if request.uri().path() == "/mcp" => {
            laravel::http::Response::from_http(crate::mcp::record_refusal(request, err).await)
        }
        Err(err) => laravel::http::Response::from_http(err.into_response()),
    }
}

async fn authorize_caller(state: &AppState, request: &Request) -> ApiResult<()> {
    use crate::access::{self, Caller};

    let caller = request.extension::<Caller>().ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })?;
    // Even a simple cross-origin browser request can change records. Refuse it before dispatch.
    if !browser_origin_allowed(request) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.origin_forbidden",
            "Cross-origin browser requests are forbidden.",
        ));
    }
    let scope = request
        .current_route()
        .map_or(access::Scope::Gateway, |route| {
            let operation = operation(request.method(), route.uri());
            if operation.is_some_and(|op| op.peer) {
                access::Scope::Peer
            } else if operation.is_some_and(|op| op.extension.is_some())
                && let Some((_, project)) =
                    route.params().iter().find(|(name, _)| name == "project")
            {
                access::Scope::Project(project.clone())
            } else {
                access::scope(request.method(), route.uri(), route.params())
            }
        });
    require_access(state, caller, &scope).await
}

/// Applies the same admission policy to a matched route and to the targets its handler resolves.
async fn require_access(
    state: &AppState,
    caller: &crate::access::Caller,
    scope: &crate::access::Scope<'_>,
) -> ApiResult<()> {
    crate::access::admit(state, caller, scope)
        .await?
        .map_err(|refused| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "node_access.required",
                "Node access is required.",
            )
            .with_details(json!({
                "consumer_node": {"name": caller.node},
                "serving_node": refused.serving.map(|name| json!({"name": name})),
            }))
        })
}

fn browser_origin_allowed(request: &Request) -> bool {
    if request.headers().contains_key("sec-fetch-site")
        && !matches!(
            request.header("sec-fetch-site"),
            Some("same-origin" | "none")
        )
    {
        return false;
    }
    if !request.headers().contains_key(header::ORIGIN) {
        return true;
    }
    let scheme = request.uri().scheme_str().unwrap_or("http");
    let host = request
        .header(header::HOST)
        .or_else(|| request.uri().authority().map(|value| value.as_str()));
    match (request.header(header::ORIGIN), host) {
        (Some(origin), Some(host)) => origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")),
        _ => false,
    }
}

pub(crate) use nodes::valid_name as valid_node_name;

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Checks `node`'s liveness at request time using the Gateway's single liveness rule: `offline()` unless it is
/// online.
pub(crate) fn require_online_at_request(
    state: &AppState,
    node: &crate::db::Node,
    offline: impl FnOnce() -> ApiError,
) -> ApiResult<()> {
    if state.presence.is_online(&node.name) {
        Ok(())
    } else {
        Err(offline())
    }
}

/// `422 code` unless node `n` runs Linux: firewall rules and Processes run only on Linux nodes.
/// `what` names the feature in the message, such as "Processes".
pub(crate) fn require_linux(n: &crate::db::Node, code: &'static str, what: &str) -> ApiResult<()> {
    if n.platform == "linux" {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            code,
            format!(
                "{what} need a Linux node; node {} runs {}",
                n.name, n.platform
            ),
        ))
    }
}

/// Loads `node` and checks its liveness at request time using the Gateway's single liveness rule.
pub(crate) async fn require_named_node_online(
    state: &AppState,
    node: &str,
    offline_code: &'static str,
) -> ApiResult<()> {
    let Some(n) = crate::db::get_node(node).await? else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            offline_code,
            format!("node {node} not found"),
        ));
    };
    require_online_at_request(state, &n, || {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            offline_code,
            format!("node {node} is offline"),
        )
    })
}

/// The node's private IPv4 address (its `host`), which the servers it runs for Instances publish on (Orbit's
/// `Node::addresses`: "Database publication requires private IPv4 addresses").
pub fn private_address(n: &crate::db::Node) -> ApiResult<std::net::Ipv4Addr> {
    n.host
        .parse::<std::net::Ipv4Addr>()
        .ok()
        .filter(std::net::Ipv4Addr::is_private)
        .ok_or_else(|| {
            ApiError::validation(
                "node",
                format!(
                    "node {} must have a private IPv4 address as its host to serve Instances, not {}",
                    n.name, n.host
                ),
            )
        })
}

/// Whether `suffix` (`ORBIT_DOMAIN_SUFFIX`) is a domain a private Route can end in.
pub fn valid_domain_suffix(suffix: &str) -> bool {
    (1..=253).contains(&suffix.len()) && suffix.split('.').all(routes::valid_dns_label)
}

/// An optional JSON body: empty (or only whitespace) means every default, whatever the `Content-Type`; anything
/// else must parse into `T`, or the reply is the API's `422 validation.failed`.
pub(crate) fn optional_json<T: serde::de::DeserializeOwned + Default>(
    bytes: &[u8],
) -> ApiResult<T> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes)
        .map_err(|e| ApiError::validation("body", format!("invalid body: {e}")))
}

/// Runs `work` in one database transaction, so a check and the writes it allows cannot interleave
/// with another request. Any error, an [`ApiError`] included, rolls the writes back.
pub async fn transaction<T>(work: impl AsyncFnOnce() -> ApiResult<T>) -> ApiResult<T> {
    let mut refused = None;
    let done = crate::db::transaction(async |_| match work().await {
        Ok(value) => Ok(value),
        Err(err) => {
            refused = Some(err);
            Err(laravel::Error::msg("rolled back"))
        }
    })
    .await;
    match (done, refused) {
        (_, Some(err)) => Err(err),
        (Ok(value), None) => Ok(value),
        (Err(err), None) => Err(err.into()),
    }
}

/// Wraps a response body as `{"data": ...}`.
pub fn data<T: serde::Serialize>(value: T) -> Json<serde_json::Value> {
    Json(json!({ "data": value }))
}

/// Wraps a page as `{"data": [...], "meta": {"next_cursor": ...}}`.
pub fn page<T: serde::Serialize>(items: T, next_cursor: Option<String>) -> Json<serde_json::Value> {
    Json(json!({ "data": items, "meta": {"next_cursor": next_cursor} }))
}

/// Release admissions return a release record whose run phase links the Operation.
fn accepted_operation_id(body: &serde_json::Value) -> Option<&str> {
    body["data"]["id"]
        .as_str()
        .or_else(|| body["data"]["phases"]["run"]["operation_id"].as_str())
}

/// The answer to a start: 202 with the Operation.
pub fn accepted(op: crate::db::Operation) -> Response {
    (StatusCode::ACCEPTED, data(operations::view(op))).into_response()
}

/// Default and largest page size.
pub const PAGE_DEFAULT: usize = 50;
pub const PAGE_MAX: usize = 200;

pub fn page_limit(limit: Option<usize>) -> ApiResult<usize> {
    match limit.unwrap_or(PAGE_DEFAULT) {
        n @ 1..=PAGE_MAX => Ok(n),
        _ => Err(ApiError::validation(
            "limit",
            format!("limit must be between 1 and {PAGE_MAX}"),
        )),
    }
}

/// Cursors are opaque to callers; inside they are a hex-encoded position.
pub fn encode_cursor(position: &str) -> String {
    position.bytes().map(|b| format!("{b:02x}")).collect()
}

pub fn decode_cursor(cursor: &str) -> ApiResult<String> {
    let invalid = || ApiError::validation("cursor", "invalid cursor");
    if !cursor.len().is_multiple_of(2) {
        return Err(invalid());
    }
    let bytes = (0..cursor.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(cursor.get(i..i + 2).ok_or_else(invalid)?, 16).map_err(|_| invalid())
        })
        .collect::<ApiResult<Vec<u8>>>()?;
    String::from_utf8(bytes).map_err(|_| invalid())
}

/// Error responses look like `{"error": {"code": ..., "message": ...}}`.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    /// Fields that say more about the refusal, such as the dependency that is off.
    details: Option<serde_json::Value>,
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            details: None,
        }
    }

    /// The error with `details` in its envelope.
    #[must_use]
    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    /// The HTTP status the error answers with.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// The error's envelope, `{"error": {"code", "message"}}`, with `details` when it has them.
    pub fn body(&self) -> serde_json::Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        json!({ "error": error })
    }

    /// The error for a status the framework answers with, such as a path no route matches.
    pub fn from_status(status: StatusCode) -> Self {
        let code = match status {
            StatusCode::NOT_FOUND => "not_found",
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            s if s.is_server_error() => "internal",
            _ => "bad_request",
        };
        Self::new(
            status,
            code,
            status.canonical_reason().unwrap_or("error").to_lowercase(),
        )
    }

    /// The error as one line, `<code>: <message>`, for an Operation that stores it.
    pub fn text(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// Orbit's validation refusal (`gw:public_http.rs::validation_error`): 422 `validation.failed`
    /// with per-field `details`.
    pub fn validation(field: &str, message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
        )
        .with_details(json!({ field: [message.into()] }))
    }

    /// Orbit's `NodeRoleValidationException` / `node_tool/roles.rs::validation`: 422
    /// `validation.failed` with an explicit top-level `message` and structured `details`.
    pub fn validation_with_details(message: impl Into<String>, details: serde_json::Value) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            message,
        )
        .with_details(details)
    }

    /// Multiple field validation errors grouped by field name into `details`.
    pub fn validation_errors<I, F, M>(errors: I) -> Self
    where
        I: IntoIterator<Item = (F, M)>,
        F: Into<String>,
        M: Into<String>,
    {
        let mut details = serde_json::Map::new();
        for (field, message) in errors {
            let entry = details
                .entry(field.into())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()));
            if let serde_json::Value::Array(list) = entry {
                list.push(serde_json::Value::String(message.into()));
            }
        }
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
        )
        .with_details(serde_json::Value::Object(details))
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
}

impl From<JsonRejection> for ApiError {
    fn from(err: JsonRejection) -> Self {
        Self::validation("body", err.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(err: QueryRejection) -> Self {
        Self::validation("query", err.body_text())
    }
}

impl From<laravel::Error> for ApiError {
    fn from(err: laravel::Error) -> Self {
        tracing::error!(%err, "database error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "database error",
        )
    }
}

impl From<orbit_extension::Refusal> for ApiError {
    fn from(refusal: orbit_extension::Refusal) -> Self {
        let status =
            StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self {
            status,
            code: refusal.code,
            message: refusal.message,
            details: refusal.details,
        }
    }
}

impl From<ApiError> for orbit_extension::Refusal {
    fn from(error: ApiError) -> Self {
        Self {
            status: error.status.as_u16(),
            code: error.code,
            message: error.message,
            details: error.details,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body())).into_response()
    }
}

impl laravel::http::IntoResponse for ApiError {
    fn into_response(self) -> laravel::http::Response {
        laravel::http::IntoResponse::into_response(axum::response::IntoResponse::into_response(
            self,
        ))
    }
}

pub type ApiResult<T = Json<serde_json::Value>> = Result<T, ApiError>;

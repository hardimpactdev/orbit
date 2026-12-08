//! HTTP API. Each resource family lives in its own module and adds its routes in `routes`.

pub(crate) mod activity;
pub(crate) mod audit;
pub(crate) mod caddy;
mod conn;
pub(crate) mod converge;
pub(crate) mod databases;
pub(crate) mod extensions;
mod firewall_rules;
mod gateway;
pub(crate) mod github;
mod github_token;
pub(crate) mod idempotency;
pub(crate) mod instances;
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
pub(crate) mod websockets;

#[cfg(test)]
mod conn_tests;
#[cfg(test)]
mod dev_render_tests;
#[cfg(test)]
mod idempotency_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod route_publication_tests;
#[cfg(test)]
pub(crate) mod tests;

use axum::{
    Json,
    extract::rejection::{JsonRejection, QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{
    container::Inject,
    http::{Next, Request, middleware},
    routing::Router,
};
use serde_json::json;

use crate::AppState;

/// Registers `/health` and every family's routes under `/api/v1`, behind the bearer token, and the GitHub App's
/// browser and webhook routes without it.
pub fn routes(route: &mut Router) {
    route.get("/health", async || Json(json!({"status": "ok"})));
    instances::power::activation_routes(route);
    // Opened by the operator's browser and by GitHub, which carry no bearer token.
    route.prefix("/api/v1").group(github::public_routes);
    route
        .prefix("/api/v1")
        .middleware(audit::record_activity)
        .middleware(require_token)
        .middleware(idempotency::handle)
        .group(|route| {
            activity::routes(route);
            realtime::routes(route);
            gateway::routes(route);
            github::routes(route);
            github_token::routes(route);
            nodes::routes(route);
            caddy::routes(route);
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
            extensions::routes(route);
        });
    route.middleware(require_token).group(crate::mcp::routes);
}

#[middleware]
async fn require_token(
    state: Inject<AppState>,
    request: Request,
    next: Next,
) -> laravel::http::Response {
    let given = request
        .header(header::AUTHORIZATION.as_str())
        .and_then(|v| v.strip_prefix("Bearer "));
    match given {
        Some(token) if constant_time_eq(token.as_bytes(), state.token.as_bytes()) => {
            next.run(request).await
        }
        _ => laravel::http::IntoResponse::into_response(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        )),
    }
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Error returned by request-time checks when the heartbeat subscriber is not current (stale,
/// disconnected, or still settling), so the Gateway cannot judge whether the node is online.
pub(crate) fn liveness_unknown(node: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "node.liveness_unknown",
        format!(
            "node {node} liveness is unknown: the Gateway's heartbeat subscriber is not current"
        ),
    )
}

/// Checks `node`'s liveness at request time using the Gateway's single liveness rule.
/// - `Online` -> `Ok(())`
/// - `Unknown` -> `503 node.liveness_unknown`
/// - `Offline` / `NotSeen` -> `offline()`
pub(crate) fn require_online_at_request(
    state: &AppState,
    node: &crate::db::Node,
    offline: impl FnOnce() -> ApiError,
) -> ApiResult<()> {
    match state.agents.liveness(node.last_seen, chrono::Utc::now()) {
        crate::heartbeats::Liveness::Online => Ok(()),
        crate::heartbeats::Liveness::Unknown => Err(liveness_unknown(&node.name)),
        crate::heartbeats::Liveness::Offline { .. } | crate::heartbeats::Liveness::NotSeen => {
            Err(offline())
        }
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
    let done = laravel::db::transaction(async |_| match work().await {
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
        Self::new(status, refusal.code, refusal.message)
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

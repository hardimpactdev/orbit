//! Shared HTTP response types and Hub admissions.
pub mod operations;
pub mod secret_json;
pub use secret_json::{SecretJson, secret_json};

use crate::AppState;
use axum::{
    Json,
    extract::rejection::{JsonRejection, QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use laravel::http::{Next, Request, middleware};
use orbit_extension::insights::FinishedPlace;
pub use orbit_extension::{Api, Operation, Recorded};
use serde_json::{Map, Value, json};

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Checks `node`'s liveness at request time using the Hub's single liveness rule: `offline()` unless it is
/// online.
pub fn require_online_at_request(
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
pub fn require_linux(n: &crate::db::Node, code: &'static str, what: &str) -> ApiResult<()> {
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

/// Loads `node` and checks its liveness at request time using the Hub's single liveness rule.
pub async fn require_named_node_online(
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

/// Refuses a new development Instance placed on `node` while a running `app-dev` relocation moves that node's
/// Instances (`409 operation.target_busy`): a create, clone, task copy or incoming transfer would land behind the
/// relocation's inventory and strand on a node that loses its role.
pub async fn refuse_app_dev_relocation(node: &str) -> ApiResult<()> {
    if crate::db::role_relocation_running("app-dev", Some(node)).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("An app-dev relocation moves the Instances of node {node}."),
        ));
    }
    Ok(())
}

/// Refuses a production Instance placed on `node`, as web node or worker node, while a running `app-prod` relocation
/// moves that node's production Instances (`409 operation.target_busy`): a create, clone, `worker_node` change or
/// incoming transfer would land behind the relocation's inventory and strand on a node that loses its role. The
/// relocation's own transfers run inside its job and never pass this check.
pub async fn refuse_app_prod_relocation(node: &str) -> ApiResult<()> {
    if crate::db::role_relocation_running("app-prod", Some(node)).await? {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("An app-prod relocation moves the production Instances of node {node}."),
        ));
    }
    Ok(())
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
    (1..=253).contains(&suffix.len())
        && suffix
            .split('.')
            .all(crate::validation::domain::valid_dns_label)
}

/// An optional JSON body: empty (or only whitespace) means every default, whatever the `Content-Type`; anything
/// else must parse into `T`, or the reply is the API's `422 validation.failed`.
pub fn optional_json<T: serde::de::DeserializeOwned + Default>(bytes: &[u8]) -> ApiResult<T> {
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

/// The answer to a start: 202 with the Operation.
pub fn accepted(op: crate::db::Operation) -> Response {
    (StatusCode::ACCEPTED, data(crate::api::operations::view(op))).into_response()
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

/// The span of a list read's `finished_from` and `finished_before`, if it has one.
pub fn finished_window(
    from: Option<&str>,
    before: Option<&str>,
) -> ApiResult<Option<std::ops::Range<chrono::DateTime<chrono::Utc>>>> {
    orbit_extension::insights::finished_window(from, before).map_err(|(parameter, message)| {
        ApiError::validation(parameter, format!("{parameter} {message}"))
    })
}

/// The place in `window` that `cursor` holds.
pub fn finished_place(
    cursor: &str,
    window: &std::ops::Range<chrono::DateTime<chrono::Utc>>,
) -> ApiResult<FinishedPlace> {
    FinishedPlace::parse(&decode_cursor(cursor)?, window)
        .ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))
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
    pub code: &'static str,
    pub message: String,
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

    /// The error with `key` set in its `details` object, keeping the details it already has.
    #[must_use]
    pub fn with_detail(mut self, key: &str, value: serde_json::Value) -> Self {
        match &mut self.details {
            Some(serde_json::Value::Object(details)) => {
                details.insert(key.to_owned(), value);
            }
            _ => self.details = Some(json!({ key: value })),
        }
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

    /// A refusal an operation in `orbit-hub-shared-operations` documents: its status and stable code come from the shared
    /// definition, so a client branches on the same code the contract names.
    pub fn refusal(
        code: &'static orbit_hub_shared_operations::ErrorCode,
        message: impl Into<String>,
    ) -> Self {
        let status = StatusCode::from_u16(code.status)
            .expect("a defined error code carries a valid HTTP status");
        Self::new(status, code.code, message)
    }
}

/// A success answer of an operation in `orbit-hub-shared-operations`: `body` sent with the documented `status` and every
/// fixed header that answer carries (`Cache-Control: no-store` on a held session).
///
/// # Panics
///
/// When `defined` documents no success with `status`: the handler answers outside its contract.
pub fn defined_answer(
    defined: &orbit_hub_shared_operations::Operation,
    status: u16,
    body: Value,
) -> Response {
    let documented = defined
        .response(status)
        .filter(|response| response.is_success())
        .unwrap_or_else(|| panic!("{} documents no {status} answer", defined.name));
    let status =
        StatusCode::from_u16(status).expect("a defined answer carries a valid HTTP status");
    let mut response = (status, Json(body)).into_response();
    for fixed in documented.headers {
        response.headers_mut().insert(
            axum::http::HeaderName::from_bytes(fixed.name.as_bytes())
                .expect("a defined header name is a valid HTTP header name"),
            axum::http::HeaderValue::from_static(fixed.value),
        );
    }
    response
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
        // Triggers raise these for whatever records a node or an Operation while the Hub's node changes its name.
        let text = err.to_string();
        for (code, message) in [
            (
                crate::db::hub_rename::NAME_RESERVED,
                crate::db::hub_rename::NAME_RESERVED_MESSAGE,
            ),
            (
                crate::db::hub_rename::IN_PROGRESS,
                "The Hub's own node is changing its name; try again once that is done.",
            ),
        ] {
            if text.contains(code) {
                return Self::conflict(code, message);
            }
        }
        if text.contains(crate::db::node_ids::UNKNOWN) {
            return Self::not_found("Node not found.");
        }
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

/// Applies the same admission policy to a matched route and to the targets its handler resolves.
pub async fn require_access(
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

/// Node names are one NATS subject token: letters, digits, `-` and `_`, at most 63.
pub fn valid_node_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A WireGuard public key: canonical base64 of exactly 32 bytes.
pub fn canonical_wireguard_key(key: &str) -> bool {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD
        .decode(key)
        .is_ok_and(|bytes| bytes.len() == 32 && STANDARD.encode(&bytes) == key)
}

pub fn decode_unique_json(content: &[u8]) -> Option<Value> {
    use serde::de::{Deserializer, MapAccess, Visitor};

    struct Fields;

    impl<'de> Visitor<'de> for Fields {
        type Value = Map<String, Value>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object with unique top-level fields")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut source: A) -> Result<Self::Value, A::Error> {
            let mut fields = Map::new();
            while let Some((key, value)) = source.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate top-level key"));
                }
            }
            Ok(fields)
        }
    }

    let value: Value = serde_json::from_slice(content).ok()?;
    if value.is_object() {
        let mut decoder = serde_json::Deserializer::from_slice(content);
        decoder.deserialize_map(Fields).map(Value::Object).ok()
    } else {
        Some(value)
    }
}
#[cfg(test)]
pub use crate::testing as tests;

pub mod audit;

static CATALOGUE: std::sync::OnceLock<Vec<Operation>> = std::sync::OnceLock::new();

pub fn register_catalogue(operations: Vec<Operation>) {
    let _ = CATALOGUE.set(operations);
}

pub fn catalogue() -> &'static [Operation] {
    CATALOGUE.get().map_or(&[], Vec::as_slice)
}

pub const PREFIX: &str = "/api/v1";

use crate::db;
pub async fn find_node(name: &str) -> ApiResult<db::Node> {
    db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

/// Refuses role work on non-Linux operator devices (`macos`, `ipados`), matching Orbit's
/// `ManagedNodeEligibility::allows` (`422 operation.kind_unavailable`).
pub fn check_managed_node_eligible(node: &db::Node, message: &str) -> ApiResult<()> {
    if node.agent && node.platform == "linux" {
        Ok(())
    } else {
        Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "operation.kind_unavailable",
            message,
        ))
    }
}

/// Resolves only the socket peer. Forwarded client headers are outside the identity boundary.
#[middleware]
pub async fn identify_caller(mut request: Request, next: Next) -> laravel::http::Response {
    // Only the in-process MCP dispatcher can supply an authenticated Caller.
    if request.extension::<crate::access::Caller>().is_some() {
        return next.run(request).await;
    }
    let peer = request
        .extension::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip());
    if let Some(socket_peer) = peer {
        let (peer, forwarded) = crate::access::resolve_peer_ip(socket_peer, request.headers());
        if forwarded {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
                    peer, 0,
                )));
            request
                .extensions_mut()
                .insert(crate::access::TrustedProxyForwarded);
        }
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

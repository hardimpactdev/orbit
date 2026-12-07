//! HTTP API. Each resource family lives in its own module and adds its routes in `router`.

mod databases;
mod gateway;
mod instances;
mod nodes;
mod operations;
mod processes;
mod projects;
mod routes;
mod websockets;

#[cfg(test)]
pub(crate) mod tests;

use axum::{
    Json, Router,
    extract::{
        Request, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;

use crate::AppState;

pub fn router(state: AppState) -> Router {
    let v1 = Router::new()
        .merge(gateway::routes())
        .merge(nodes::routes())
        .merge(operations::routes())
        .merge(processes::routes())
        .merge(projects::routes())
        .merge(instances::routes())
        .merge(routes::routes())
        .merge(databases::routes())
        .merge(websockets::routes())
        .route_layer(middleware::from_fn_with_state(state.clone(), require_token));

    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .nest("/api/v1", v1)
        .with_state(state)
}

async fn require_token(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    match given {
        Some(token) if constant_time_eq(token.as_bytes(), state.token.as_bytes()) => {
            next.run(req).await
        }
        _ => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing or invalid bearer token",
        )
        .into_response(),
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Whether `suffix` (`ORBIT_DOMAIN_SUFFIX`) is a domain a private Route can end in.
pub fn valid_domain_suffix(suffix: &str) -> bool {
    !suffix.starts_with("*.") && routes::normalize_domain(suffix).as_deref() == Some(suffix)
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
        _ => Err(ApiError::validation(format!(
            "limit must be between 1 and {PAGE_MAX}"
        ))),
    }
}

/// Cursors are opaque to callers; inside they are a hex-encoded position.
pub fn encode_cursor(position: &str) -> String {
    position.bytes().map(|b| format!("{b:02x}")).collect()
}

pub fn decode_cursor(cursor: &str) -> ApiResult<String> {
    let invalid = || ApiError::validation("invalid cursor");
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
}

impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation_failed",
            message,
        )
    }

    pub fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }
}

impl From<JsonRejection> for ApiError {
    fn from(err: JsonRejection) -> Self {
        Self::validation(err.body_text())
    }
}

impl From<QueryRejection> for ApiError {
    fn from(err: QueryRejection) -> Self {
        Self::validation(err.body_text())
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(err: rusqlite::Error) -> Self {
        tracing::error!(%err, "database error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "database error",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"error": {"code": self.code, "message": self.message}})),
        )
            .into_response()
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

//! Owned by fw-impl-list. Placeholder from the lead's shared interface commit: the route and MCP tool are registered and
//! answer 501 until the owner's implementation replaces this file.

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Value, json};

use crate::activity_http::{request_id, respond};

pub async fn list(ConnectInfo(peer): ConnectInfo<SocketAddr>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = audited(peer, Ok(query.as_deref()), &request_id).await;
    respond(status, &request_id, body)
}

pub async fn audited(_peer: SocketAddr, _query: Result<Option<&str>, String>, _request_id: &str) -> (StatusCode, Value) {
    (StatusCode::NOT_IMPLEMENTED, json!({"error": {"code": "spike.not_implemented", "message": "Not implemented yet.", "details": {}}}))
}

//! Owned by fw-impl-remove. Placeholder from the lead's shared interface commit: the route and MCP tool are registered and
//! answer 501 until the owner's implementation replaces this file.

use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Path};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Value, json};

use crate::activity_http::{request_id, respond};
use crate::firewall::Key;

pub async fn remove(ConnectInfo(peer): ConnectInfo<SocketAddr>, Path(node): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = admitted(peer, &node, &body, None, &request_id).await;
    respond(status, &request_id, body)
}

pub async fn admitted(_peer: SocketAddr, _node: &str, _content: &[u8], _key: Key, _request_id: &str) -> (StatusCode, Value) {
    (StatusCode::NOT_IMPLEMENTED, json!({"error": {"code": "spike.not_implemented", "message": "Not implemented yet.", "details": {}}}))
}

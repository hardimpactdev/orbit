//! `POST /mcp` for one tool, `activity-show`, mirroring the PHP Gateway's MCP endpoint (routes/ai.php, OrbitServer,
//! ExtensionAwareCallTool, ApiOperationTool, ApiDispatcher) as recorded by `http/mcp_probe.py`:
//!
//! - EnsureRequestId on the outer request (its id is echoed; it is not linked to the tool's inner request).
//! - RequireActiveWireGuardPeer before JSON-RPC: HTTP 403 with `details: []` (the API group's NormalizeErrorDetails
//!   does not run on /mcp).
//! - Stateless JSON over HTTP: no session header and no SSE. A notification answers HTTP 202 with no body.
//! - `initialize` echoes a protocol version in `2025-11-25`, `2025-06-18`, `2025-03-26`, else answers the first.
//!   Intentionally narrower than PHP: it advertises only the `tools` capability, with instructions for this one tool.
//! - `tools/list` lists `activity-show` only, rendered from the PHP manifest (`resources/mcp/tools.json`) as
//!   ApiOperationTool::toArray() does.
//! - `tools/call activity-show` runs the audited operation (crate::activity_http::audited) as an inner request with a
//!   fresh request id and the caller's address. A status >= 400 is an error result whose text is
//!   `{"status", ...envelope}`; otherwise the text is the API JSON. Both are compact, with unescaped slashes.
//! - Errors: unknown tool -32602 (HTTP 400), unknown method -32601 (HTTP 404), parse error -32700 (HTTP 400).
//!
//! Deliberately different from PHP: a missing, null, empty or non-scalar `activity` is refused before dispatch with an
//! error result (`validation.failed`, 422). PHP's dispatcher instead empties the path segment and serves the
//! `activity:list` route, returning a list for an invalid call.

use std::net::SocketAddr;
use std::sync::LazyLock;

use laravel::axum::body::Bytes;
use laravel::axum::extract::ConnectInfo;
use laravel::axum::http::{HeaderMap, HeaderValue, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::activity_http::{audited, request_id, respond};

const TOOL: &str = "activity-show";
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// Instructions for the one tool this endpoint serves (PHP's OrbitServer describes its whole catalogue).
const INSTRUCTIONS: &str = "Read Orbit Gateway command activity. This endpoint serves one tool, `activity-show`, which returns one Activity as the Gateway API's JSON: `{\"data\": ..., \"meta\": {\"request_id\": ...}}`.\n\n- You act as the Node whose WireGuard address your connection comes from. A `403` with `peer.identity_unknown` means that address is not an active Node; `node_access.required` means your Node has no access edge to the Gateway.\n- Pass the numeric Activity ID as `activity`. A failed call returns `{\"status\", \"error\": {\"code\", \"message\", \"details\"}}`; `http.404` means no such Activity, and `validation.failed` names the invalid argument in `details`.\n- `meta.request_id` identifies the read in the Gateway's activity log.";

/// The `activity-show` entry of the PHP manifest, as `tools/list` renders it, or None when the manifest lacks it.
static ENTRY: LazyLock<Option<Value>> = LazyLock::new(|| {
    let path = std::env::var("SPIKE_MCP_MANIFEST").unwrap_or_else(|_| "/srv/workspace/apps/gateway/resources/mcp/tools.json".into());
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let tools = manifest.get("tools").and_then(Value::as_array).or_else(|| manifest.as_array())?;
    let tool = tools.iter().find(|t| t["name"] == TOOL)?;
    let method = tool["method"].as_str().unwrap_or_default();
    let mut schema = tool["input_schema"].clone();
    if !schema["properties"].is_object() {
        schema["properties"] = json!({});
    }
    Some(json!({
        "name": tool["name"], "title": tool["title"], "description": tool["description"], "inputSchema": schema,
        "annotations": {
            "readOnlyHint": method == "GET",
            "destructiveHint": tool["destructive"].as_bool().unwrap_or(false),
            "idempotentHint": matches!(method, "GET" | "PUT" | "DELETE"),
            "openWorldHint": false,
        },
    }))
});

fn json_response(status: StatusCode, request_id: &str, body: &Value) -> Response {
    respond(status, request_id, body.clone())
}

fn rpc_error(status: StatusCode, request_id: &str, id: Option<&Value>, code: i64, message: &str) -> Response {
    let mut body = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    if let Some(id) = id {
        body["id"] = id.clone();
        // PHP orders `id` before `error`; key order does not change the parsed reply.
    }
    json_response(status, request_id, &body)
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// PHP's `(string)` of a scalar path argument, or None when PHP would empty the path segment (and fall through to
/// `activity:list`), which this port refuses instead.
fn path_argument(value: Option<&Value>) -> Option<String> {
    let text = match value? {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.as_i64().map_or_else(|| n.as_f64().map(|f| if f.fract() == 0.0 && f.abs() < 1e15 { format!("{f:.0}") } else { f.to_string() }).unwrap_or_default(), |i| i.to_string()),
        Value::Bool(true) => "1".to_owned(),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

pub async fn handle(ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    let outer = request_id(&headers);
    let ip = peer.ip().to_canonical().to_string();
    let known = laravel::db::connection("gateway")
        .map(|db| db.query("select id from nodes where wireguard_ip = ? and status = 'active' limit 1").bind(ip));
    let known = match known {
        Ok(query) => query.scalar::<i64>().await.ok().flatten().is_some(),
        Err(_) => false,
    };
    if !known {
        return json_response(StatusCode::FORBIDDEN, &outer, &json!({"error": {"code": "peer.identity_unknown",
            "message": "Active WireGuard peer identity required.", "details": []}}));
    }

    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(StatusCode::BAD_REQUEST, &outer, None, -32700, "Parse error: Invalid JSON was received by the server.");
    };
    let Some(id) = request.get("id").filter(|id| !id.is_null()) else {
        let mut accepted = StatusCode::ACCEPTED.into_response();
        accepted.headers_mut().insert("content-type", HeaderValue::from_static("application/json"));
        if let Ok(value) = HeaderValue::from_str(&outer) {
            accepted.headers_mut().insert("x-orbit-request-id", value);
        }
        return accepted;
    };
    let method = request["method"].as_str().unwrap_or_default();
    let params = &request["params"];
    let result = match method {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or_default();
            let version = SUPPORTED_VERSIONS.iter().find(|v| **v == requested).unwrap_or(&SUPPORTED_VERSIONS[0]);
            json!({"protocolVersion": version,
                // Only what this endpoint implements (PHP also advertises resources and prompts).
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "Orbit Gateway", "version": "1.0.0"}, "instructions": INSTRUCTIONS})
        }
        "tools/list" => json!({"tools": ENTRY.iter().cloned().collect::<Vec<_>>()}),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default();
            if name != TOOL || ENTRY.is_none() {
                return rpc_error(StatusCode::BAD_REQUEST, &outer, Some(id), -32602, &format!(
                    "Tool [{name}] not found. The Gateway's tool list may have changed since this client listed it: list the tools again, or reconnect the MCP server."));
            }
            match path_argument(params["arguments"].get("activity")) {
                None => tool_result(json!({"status": 422, "error": {"code": "validation.failed",
                    "message": "The activity field is required and must be a scalar.",
                    "details": {"activity": ["The activity field is required and must be a scalar."]}}}).to_string(), true),
                Some(activity) => {
                    // The inner request: a fresh request id, the caller's address, no query input.
                    let inner = uuid::Uuid::new_v4().to_string();
                    let (status, mut body) = audited(peer, activity, &inner, None).await;
                    if status.as_u16() >= 400 {
                        if let Value::Object(envelope) = body {
                            let mut with_status = serde_json::Map::new();
                            with_status.insert("status".into(), json!(status.as_u16()));
                            with_status.extend(envelope);
                            body = Value::Object(with_status);
                        }
                        tool_result(body.to_string(), true)
                    } else {
                        tool_result(body.to_string(), false)
                    }
                }
            }
        }
        _ => return rpc_error(StatusCode::NOT_FOUND, &outer, Some(id), -32601, &format!("The method [{method}] was not found.")),
    };
    json_response(StatusCode::OK, &outer, &json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

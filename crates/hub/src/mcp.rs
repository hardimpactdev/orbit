//! `POST /mcp` (`mcp:tools`): every API operation as an MCP tool over streamable HTTP.
//!
//! - Stateless JSON-RPC 2.0 over HTTP: no session header, no `GET` event stream, no search endpoint. A notification
//!   (no `id`) answers `202` with no body.
//! - `initialize` echoes a protocol version the Hub speaks, else answers its newest, with the instructions below.
//! - `tools/list` lists the named routes in [`api::catalogue`] using inputs from OpenAPI or the extension. Each tool is named
//!   `<family>-<verb>` (`node:list` is `node-list`). HTTP-only routes have no tool. A disabled extension's tools
//!   leave the list, and a call to one is refused with 409 `extension.disabled`.
//! - `tools/call` sends arguments as path parameters, query parameters, and a JSON body using the route's input schema.
//!   The Hub's router applies authorization, validation and redaction using the authenticated WireGuard caller.
//!   MCP returns a single bounded result, so use HTTP to follow logs.
//! - A status of 400 or more is an error result whose text is `{"status", "error": {...}}`. A `202` started an
//!   Operation: the text is `{"operation": {...}, "poll": {"tool": "operation-show", "after_seconds": 2}}`.
//! - Errors: parse error -32700 (HTTP 400), invalid request -32600 (HTTP 400), unknown tool -32602 (HTTP 400),
//!   unknown method -32601 (HTTP 404).

use std::sync::{Arc, OnceLock};
use std::{net::SocketAddr, time::Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use orbit_extension::ToolInput;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::access::Caller;
use crate::api::{self, ApiError, Operation, audit};
use crate::db;

/// The protocol versions the Hub speaks, newest first.
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// The largest JSON-RPC request the endpoint reads.
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

/// The largest HTTP response the MCP adapter buffers for a tool result. The largest one that no request can narrow is the API
/// document (`hub:openapi`), which is a little over 2 MiB.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub use orbit_hub_core::validation::ToolCall;

struct RouteInput {
    key: (&'static str, &'static str),
    input: ToolInput,
}

include!(concat!(env!("OUT_DIR"), "/mcp_inputs.rs"));

fn route_input(operation: &Operation) -> Result<&ToolInput, ApiError> {
    let key = (operation.method.as_str(), operation.path.as_str());
    INPUTS
        .iter()
        .find(|input| input.key == key)
        .map(|route| &route.input)
        .or(operation.tool_input.as_ref())
        .ok_or_else(|| {
            tracing::error!(method = key.0, path = key.1, "MCP route missing input");
            internal()
        })
}

/// What the server tells a client about its tools when it connects.
pub const INSTRUCTIONS: &str = "Operate an Orbit fleet through the Hub. Every tool is one Hub API operation and returns the API's JSON, usually `{\"data\": ...}` or `{\"data\": [...], \"meta\": {\"next_cursor\": ...}}`.

- You act as the node at your connection’s WireGuard address. An HTTP 403 `peer.identity_unknown` means the address belongs to no active node. A 403 `node_access.required` means the caller lacks access to the serving node.
- Tool names follow `<family>-<verb>`, for example `node-list`, `instance-show`, `process-restart`. Path parameters such as `node` or `instance` are arguments of the same name. List or show a record before changing it.
- A failed call returns the API error envelope `{\"status\", \"error\": {\"code\", \"message\"}}`. Use `error.code` to decide what to do next; `validation.failed` lists invalid arguments in `error.details`.
- Each tool that starts an operation returns at once with `{\"operation\": {...}, \"poll\": {\"tool\": \"operation-show\", \"after_seconds\": 2}}`. Follow it with `operation-show` and the Operation's `id`. Wait `poll.after_seconds`, then the `poll_after_seconds` of each reply (null once the Operation has ended), between reads until `status` is `succeeded`, `failed`, or `cancelled`, then read `result` and `error`. After a lost context, use `operation-list` with `status` `running` or `queued` to find unfinished operations.
- Destructive tools are annotated as such. Confirm with the user before removing Nodes, Instances, databases, or Routes.";

/// The Hub's own router, which runs each tool call as an inner request. It is the application's router, so it is
/// set once the application is built ([`Dispatch::install`]).
#[derive(Clone, Debug, Default)]
pub struct Dispatch(Arc<OnceLock<Router>>);

impl Dispatch {
    /// Gives the endpoint the application's router.
    pub fn install(&self, app: &laravel::Application) {
        let _ = self.0.set(app.clone().into_router());
    }
}

/// The MCP tool name of an operation: `node:role:add` is `node-role-add`.
pub fn tool_name(operation: &Operation) -> String {
    operation.name.replace(':', "-")
}

/// The path parameters of an operation, in order: `{node}` and `{role}` of `/nodes/{node}/roles/{role}`.
fn path_parameters(path: &str) -> impl Iterator<Item = &str> {
    path.split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
}

fn log_tool(operation: &Operation) -> bool {
    matches!(operation.name, "instance:logs" | "process:logs")
}

fn teardown_tool(operation: &Operation) -> bool {
    operation.name.starts_with("instance:teardown-step:")
}

/// One tool as `tools/list` shows it.
fn tool(operation: &Operation) -> Result<Value, ApiError> {
    let input = route_input(operation)?;
    let mut description = format!(
        "`{}` {} {}.",
        operation.name, operation.method, operation.path
    );
    if log_tool(operation) {
        description.push_str(
            " MCP returns one result and cannot follow a stream. Use the HTTP API for follow=true.",
        );
    }
    if teardown_tool(operation) {
        description.push_str(" Results omit teardown commands. Use the HTTP API to read commands.");
    }
    Ok(json!({
        "name": tool_name(operation),
        "title": operation.name,
        "description": description,
        "inputSchema": (input.schema)(),
        "annotations": {
            "readOnlyHint": operation.method == Method::GET,
            "destructiveHint": operation.method == Method::DELETE,
            "idempotentHint": matches!(operation.method, Method::GET | Method::PUT | Method::DELETE),
            "openWorldHint": false,
        },
    }))
}

#[derive(Deserialize)]
struct RpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
struct ToolParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// Handles MCP after the Hub authenticates and admits the WireGuard caller.
pub(crate) async fn handle(request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let request_id = audit::request_id(
        parts
            .headers
            .get(audit::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    let mut response = handle_rpc(&parts, body, &request_id).await;
    audit::set_request_id(response.headers_mut(), &request_id);
    response
}

async fn handle_rpc(parts: &Parts, body: Body, request_id: &str) -> Response {
    let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            None,
            -32700,
            "The request body could not be read.",
        );
    };
    let message: Value = match serde_json::from_slice(&body) {
        Ok(message) => message,
        Err(_) => return rpc_error(StatusCode::BAD_REQUEST, None, -32700, "Invalid JSON."),
    };
    let Ok(message) = serde_json::from_value::<RpcRequest>(message) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            None,
            -32600,
            "Send one JSON-RPC request object.",
        );
    };
    let Some(id) = message.id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match message.method.as_str() {
        "initialize" => initialize(&message.params),
        "ping" => json!({}),
        "tools/list" => match list().await {
            Ok(tools) => json!({ "tools": tools }),
            Err(err) => {
                return rpc_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Some(&id),
                    -32603,
                    &err.text(),
                );
            }
        },
        "tools/call" => {
            let Ok(params) = serde_json::from_value::<ToolParams>(message.params) else {
                return rpc_error(
                    StatusCode::BAD_REQUEST,
                    Some(&id),
                    -32602,
                    "A tool name is required.",
                );
            };
            let audit = ToolAudit {
                request_id,
                caller: parts.extensions.get::<Caller>(),
                peer: parts.extensions.get::<ConnectInfo<SocketAddr>>(),
                started: Instant::now(),
                created_at: Utc::now(),
            };
            if let Some(operation) = route_tool(&params.name) {
                call(operation, &params.arguments, parts, &audit).await
            } else {
                return rpc_error(
                    StatusCode::BAD_REQUEST,
                    Some(&id),
                    -32602,
                    &format!(
                        "Tool [{}] not found. List the tools again or reconnect the MCP server.",
                        params.name
                    ),
                );
            }
        }
        method => {
            return rpc_error(
                StatusCode::NOT_FOUND,
                Some(&id),
                -32601,
                &format!("The method [{method}] was not found."),
            );
        }
    };
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"jsonrpc": "2.0", "id": id, "result": result})),
    )
        .into_response()
}

fn route_tool(name: &str) -> Option<&'static Operation> {
    api::catalogue()
        .iter()
        .find(|op| op.tool && tool_name(op) == name)
}

/// Every API operation's tool, including routes of enabled extensions.
async fn list() -> Result<Vec<Value>, ApiError> {
    let enabled = db::extensions::enabled().await?;
    api::catalogue()
        .iter()
        .filter(|op| {
            op.tool
                && op
                    .extension
                    .is_none_or(|slug| enabled.iter().any(|on| on == slug))
        })
        .map(tool)
        .collect()
}

fn initialize(params: &Value) -> Value {
    let requested = params["protocolVersion"].as_str().unwrap_or_default();
    let version = SUPPORTED_VERSIONS
        .iter()
        .find(|v| **v == requested)
        .unwrap_or(&SUPPORTED_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "Orbit Hub", "version": env!("CARGO_PKG_VERSION")},
        "instructions": INSTRUCTIONS,
    })
}

fn rpc_error(status: StatusCode, id: Option<&Value>, code: i64, message: &str) -> Response {
    let mut body = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}});
    if let Some(id) = id {
        body["id"] = id.clone();
    }
    (status, Json(body)).into_response()
}

/// Runs the tool as a typed HTTP request, so authorization and Activity use the same path as HTTP.
async fn call(
    operation: &Operation,
    arguments: &Value,
    parts: &Parts,
    audit: &ToolAudit<'_>,
) -> Value {
    let response: Result<Response, ApiError> = async {
        if log_tool(operation) && (arguments["follow"] == true || arguments["follow"] == "true") {
            return Err(streaming_unsupported());
        }
        let mut request = inner_request(operation, arguments)?;
        let caller = audit.caller.ok_or_else(internal)?;
        request.extensions_mut().insert(caller.clone());
        request.extensions_mut().insert(ToolCall);
        request
            .extensions_mut()
            .insert(orbit_extension::Caller::from(caller));
        if let Some(peer) = audit.peer {
            request.extensions_mut().insert(*peer);
        }
        for name in [
            header::HOST.as_str(),
            "x-forwarded-proto",
            "idempotency-key",
        ] {
            if let Some(value) = parts.headers.get(name) {
                request.headers_mut().insert(name, value.clone());
            }
        }
        audit::set_request_id(request.headers_mut(), audit.request_id);
        let dispatch = laravel::container::resolve::<Dispatch>().await?;
        let router = dispatch.0.get().ok_or_else(internal)?;
        Ok(match router.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        })
    }
    .await;
    match response {
        Ok(response) => response_result(response, teardown_tool(operation)).await,
        Err(err) => {
            audit.record_route_refusal(operation, arguments, &err).await;
            error_result(&err)
        }
    }
}

fn streaming_unsupported() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "mcp.streaming_unsupported",
        "MCP returns one result and cannot follow a stream. Use the HTTP API for streaming.",
    )
}

async fn response_result(response: Response, protect_step_command: bool) -> Value {
    let (parts, body) = response.into_parts();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim();
    if [
        "application/x-ndjson",
        "application/ndjson",
        "text/event-stream",
    ]
    .iter()
    .any(|stream_type| content_type.eq_ignore_ascii_case(stream_type))
    {
        return error_result(&streaming_unsupported());
    }
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return error_result(&internal());
        };
        if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
            return error_result(&ApiError::new(
                StatusCode::BAD_GATEWAY,
                "mcp.response_too_large",
                "The tool response exceeds 4 MiB. Narrow the request or use the HTTP API.",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    api_result(parts.status, &bytes, protect_step_command)
}

fn internal() -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "Internal error.",
    )
}

fn error_result(err: &ApiError) -> Value {
    let mut body = err.body();
    body["status"] = json!(err.status().as_u16());
    tool_result(body.to_string(), true)
}

struct ToolAudit<'a> {
    request_id: &'a str,
    caller: Option<&'a Caller>,
    peer: Option<&'a ConnectInfo<SocketAddr>>,
    started: Instant,
    created_at: DateTime<Utc>,
}

impl ToolAudit<'_> {
    async fn record_route_refusal(
        &self,
        operation: &Operation,
        arguments: &Value,
        error: &ApiError,
    ) {
        if !operation.audit() {
            return;
        }
        let operation_param = match operation.name {
            "operation:show" => Some("id"),
            "operation:cancel" => Some("operation"),
            _ => None,
        };
        let operation_id = operation_param
            .and_then(|param| arguments[param].as_str())
            .filter(|id| uuid::Uuid::parse_str(id).is_ok());
        let mut path = operation.path.clone();
        // A refusal before routing has no validated path parameters. Keep only the identifiers
        // the Activity contract allows from a refused MCP call.
        for param in path_parameters(&operation.path) {
            let value = match param {
                param if Some(param) == operation_param => operation_id.map(str::to_owned),
                "activity" => arguments[param].as_i64().map(|id| id.to_string()),
                "extension" => arguments[param]
                    .as_str()
                    .filter(|slug| {
                        !slug.is_empty()
                            && slug
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
                    .map(str::to_owned),
                _ => None,
            };
            if let Some(value) = value {
                path = path.replace(&format!("{{{param}}}"), &value);
            }
        }
        let arguments = if arguments.to_string().len() <= audit::LARGEST_RECORDED_BODY as usize {
            arguments
        } else {
            &Value::Null
        };
        let (query, input) = if operation.method == Method::GET {
            (arguments, &Value::Null)
        } else {
            (&Value::Null, arguments)
        };
        audit::Call {
            request_id: self.request_id,
            command: operation.name,
            activity: operation.activity,
            method: &operation.method,
            path: &path,
            caller_node: self.caller.map(|caller| caller.node.clone()),
            caller_ip: self.peer.map(|peer| peer.0.ip().to_canonical().to_string()),
            target: operation_id.map(|id| ("operation", id)),
            parent_node: None,
            query,
            input,
            started: self.started,
            created_at: self.created_at,
        }
        .record(error.status(), &error.body())
        .await;
    }
}

/// Records recognized tool calls that the outer WireGuard admission refuses.
pub(crate) async fn record_refusal(request: laravel::http::Request, error: ApiError) -> Response {
    let (parts, body) = request.into_http().into_parts();
    let request_id = audit::request_id(
        parts
            .headers
            .get(audit::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    let audit = ToolAudit {
        request_id: &request_id,
        caller: parts.extensions.get::<Caller>(),
        peer: parts.extensions.get::<ConnectInfo<SocketAddr>>(),
        started: Instant::now(),
        created_at: Utc::now(),
    };
    if let Ok(bytes) = axum::body::to_bytes(body, MAX_REQUEST_BYTES).await
        && let Ok(request) = serde_json::from_slice::<RpcRequest>(&bytes)
        && request.method == "tools/call"
        && let Ok(params) = serde_json::from_value::<ToolParams>(request.params)
        && let Some(operation) = route_tool(&params.name)
    {
        audit
            .record_route_refusal(operation, &params.arguments, &error)
            .await;
    }
    let mut response = error.into_response();
    audit::set_request_id(response.headers_mut(), &request_id);
    response
}

/// Places tool arguments in the HTTP request using the same input as `tools/list`.
fn inner_request(operation: &Operation, arguments: &Value) -> Result<Request, ApiError> {
    let mut rest = match arguments {
        Value::Object(map) => map.clone(),
        Value::Null => Map::new(),
        _ => {
            return Err(ApiError::validation(
                "arguments",
                "arguments must be an object",
            ));
        }
    };
    let input = route_input(operation)?;
    let mut path = operation.path.clone();
    for &name in input.path {
        let value = match rest.remove(name) {
            Some(Value::String(s)) if !s.is_empty() => s,
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
            _ => {
                return Err(ApiError::validation(
                    name,
                    "required and must be a non-empty string or integer",
                ));
            }
        };
        path = path.replace(&format!("{{{name}}}"), &encode(&value));
    }
    let mut pairs = Vec::new();
    let mut body = Map::new();
    for (key, value) in rest {
        if input.query.contains(&key.as_str()) {
            let text = match value {
                Value::Null => continue,
                Value::String(s) => s,
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Array(_) | Value::Object(_) => {
                    return Err(ApiError::validation(
                        &key,
                        "must be a string, a number or a boolean",
                    ));
                }
            };
            pairs.push(format!("{}={}", encode(&key), encode(&text)));
        } else if let Some(aliases) = input.body {
            // HTTP owns body validation, including extensions' open-ended request fields.
            let key = aliases
                .iter()
                .find_map(|&(argument, member)| (argument == key).then(|| member.to_owned()))
                .unwrap_or(key);
            body.insert(key, value);
        } else {
            return Err(ApiError::validation(&key, "is not a supported argument"));
        }
    }
    if !pairs.is_empty() {
        path = format!("{path}?{}", pairs.join("&"));
    }
    let body = (input.body.is_some() && (operation.method != Method::DELETE || !body.is_empty()))
        .then(|| Value::Object(body).to_string());
    let builder = axum::http::Request::builder()
        .method(operation.method.clone())
        .uri(path)
        .header(header::ACCEPT, "application/json")
        .header("x-orbit-client", "mcp");
    match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body)),
        None => builder.body(Body::empty()),
    }
    .map_err(|_| ApiError::validation("arguments", "the arguments do not make a valid request"))
}

/// Percent-encodes everything but unreserved characters (RFC 3986), for a path segment or a query part.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// The API's answer as a tool result: a status of 400 or more as an error with the envelope, a started Operation with
/// its poll hint, else the API JSON.
fn api_result(status: StatusCode, body: &[u8], protect_step_command: bool) -> Value {
    let json = serde_json::from_slice::<Value>(body).ok();
    if status.as_u16() >= 400 {
        let text = match json {
            Some(Value::Object(envelope)) => {
                let mut with_status = Map::new();
                with_status.insert("status".into(), json!(status.as_u16()));
                with_status.extend(envelope);
                Value::Object(with_status).to_string()
            }
            _ => format!("HTTP {}", status.as_u16()),
        };
        return tool_result(text, true);
    }
    let Some(mut json) = json else {
        if protect_step_command {
            return error_result(&internal());
        }
        let text = String::from_utf8_lossy(body);
        let text = if text.trim().is_empty() {
            format!("Done (HTTP {}).", status.as_u16())
        } else {
            text.into_owned()
        };
        return tool_result(text, false);
    };
    if protect_step_command {
        let data = &mut json["data"];
        let steps = match data {
            Value::Array(steps) => steps.as_mut_slice(),
            step => std::slice::from_mut(step),
        };
        for step in steps {
            if let Some(step) = step.as_object_mut() {
                step.remove("command");
            }
        }
    }
    if status == StatusCode::ACCEPTED && json["data"].is_object() {
        let data = json["data"].take();
        let (operation, release, after) = if data.get("poll_after_seconds").is_none()
            && data["phases"]["run"]["operation_id"].is_string()
        {
            let op = json!({
                "id": data["phases"]["run"]["operation_id"],
                "status": data["outcome"],
            });
            (op, Some(data), json!(2))
        } else {
            let after = data["poll_after_seconds"].clone();
            (data, None, after)
        };
        let mut started = json!({
            "operation": operation,
            "poll": {"tool": "operation-show", "after_seconds": after},
        });
        if let Some(release) = release {
            started["release"] = release;
        }
        if let Some(meta) = json.get("meta") {
            started["meta"] = meta.clone();
        }
        return tool_result(started.to_string(), false);
    }
    tool_result(json.to_string(), false)
}
#[cfg(test)]
#[path = "mcp_tests.rs"]
mod tests;

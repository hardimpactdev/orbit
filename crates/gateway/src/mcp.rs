//! `POST /mcp` (`mcp:tools`): every API operation as an MCP tool over streamable HTTP.
//!
//! - Stateless JSON-RPC 2.0 over HTTP: no session header, no `GET` event stream, no search endpoint. A notification
//!   (no `id`) answers `202` with no body.
//! - `initialize` echoes a protocol version the Gateway speaks, else answers its newest, with the instructions below.
//! - `tools/list` lists [`api::catalogue`], the same table the HTTP API registers: one tool per operation, named
//!   `<family>-<verb>` (`node:list` is `node-list`). `GET` tools are read-only, `DELETE` tools destructive. Then come
//!   the tools of every extension that is on ([`orbit_extension::Extension::tools`]); a disabled extension's tools
//!   leave the list, and a call to one is refused with 409 `extension.disabled` as an error result. An operation
//!   registered HTTP only ([`api::Api::http_only`], such as `github:app:adopt`, which takes an App key) has no tool. Every extension's
//!   tools exist whatever the switches say; only the list and the call check them.
//! - `tools/call` runs the operation as an inner request through the Gateway's own router, with the authenticated WireGuard caller
//!   and socket address, so the caller check, validation and redaction apply as they do over HTTP. Path
//!   parameters come from the arguments of the same name; the other arguments are the query of a `GET` and the JSON
//!   body of every other method (a `DELETE` sends one only when arguments remain).
//! - A status of 400 or more is an error result whose text is `{"status", "error": {...}}`. A `202` started an
//!   Operation: the text is `{"operation": {...}, "poll": {"tool": "operation-show", "after_seconds": 2}}`.
//! - Errors: parse error -32700 (HTTP 400), invalid request -32600 (HTTP 400), unknown tool -32602 (HTTP 400),
//!   unknown method -32601 (HTTP 404).

use std::sync::{Arc, OnceLock};
use std::{net::SocketAddr, time::Instant};

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{Method, StatusCode, header, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use orbit_extension::{Host, Tool};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::access::Caller;
use crate::api::{self, ApiError, Operation, audit, extensions as ext};
use crate::{db, extensions::registry};

/// The protocol versions the Gateway speaks, newest first.
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// The largest JSON-RPC request the endpoint reads.
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

/// What the server tells a client about its tools when it connects.
pub const INSTRUCTIONS: &str = "Operate an Orbit fleet through the Gateway. Every tool is one Gateway API operation and returns the API's JSON, usually `{\"data\": ...}` or `{\"data\": [...], \"meta\": {\"next_cursor\": ...}}`.

- You act as the node at your connection’s WireGuard address. An HTTP 403 `peer.identity_unknown` means the address belongs to no active node. A 403 `node_access.required` means the caller lacks access to the serving node.
- Tool names follow `<family>-<verb>`, for example `node-list`, `instance-show`, `process-restart`. Path parameters such as `node` or `instance` are arguments of the same name. List or show a record before changing it.
- A failed call returns the API error envelope `{\"status\", \"error\": {\"code\", \"message\"}}`. Use `error.code` to decide what to do next; `validation.failed` lists invalid arguments in `error.details`.
- Each tool that starts an operation returns at once with `{\"operation\": {...}, \"poll\": {\"tool\": \"operation-show\", \"after_seconds\": 2}}`. Follow it with `operation-show` and the Operation's `id`. Wait `poll.after_seconds`, then the `poll_after_seconds` of each reply (null once the Operation has ended), between reads until `status` is `succeeded`, `failed`, or `cancelled`, then read `result` and `error`. After a lost context, `operation-list` with `status` `running` finds unfinished operations.
- Destructive tools are annotated as such. Confirm with the user before removing Nodes, Instances, databases, or Routes.";

/// The Gateway's own router, which runs each tool call as an inner request. It is the application's router, so it is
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

/// One tool as `tools/list` shows it.
pub fn tool(operation: &Operation) -> Value {
    let parameters: Vec<&str> = path_parameters(&operation.path).collect();
    let properties: Map<String, Value> = parameters
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                json!({"type": ["string", "integer"], "description": format!("The `{{{name}}}` of the path.")}),
            )
        })
        .collect();
    let rest = if operation.method == Method::GET {
        "Other arguments are sent as the query string."
    } else {
        "Other arguments are sent as the JSON body."
    };
    json!({
        "name": tool_name(operation),
        "title": operation.name,
        "description": format!("`{}` {} {}. {rest}", operation.name, operation.method, operation.path),
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": parameters,
            "additionalProperties": true,
        },
        "annotations": {
            "readOnlyHint": operation.method == Method::GET,
            "destructiveHint": operation.method == Method::DELETE,
            "idempotentHint": matches!(operation.method, Method::GET | Method::PUT | Method::DELETE),
            "openWorldHint": false,
        },
    })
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

/// Handles MCP after the Gateway authenticates and admits the WireGuard caller.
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
            } else if let Some((slug, tool)) = extension_tool(&params.name) {
                call_extension(slug, &tool, params.arguments, &audit).await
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

fn extension_tool(name: &str) -> Option<(&'static str, Tool)> {
    registry().iter().find_map(|extension| {
        extension
            .tools()
            .into_iter()
            .find(|tool| tool.name == name)
            .map(|tool| (extension.slug(), tool))
    })
}

/// Every API operation's tool, then the tools of every extension that is on.
async fn list() -> Result<Vec<Value>, ApiError> {
    let enabled = db::extensions::enabled().await?;
    let mut tools: Vec<Value> = api::catalogue()
        .iter()
        .filter(|op| {
            op.tool
                && op
                    .extension
                    .is_none_or(|slug| enabled.iter().any(|on| on == slug))
        })
        .map(tool)
        .collect();
    for extension in registry().iter() {
        if !enabled.iter().any(|on| on == extension.slug()) {
            continue;
        }
        tools.extend(extension.tools().into_iter().map(|t| {
            json!({
                "name": t.name,
                "title": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
                "annotations": {
                    "readOnlyHint": t.read_only,
                    "destructiveHint": false,
                    "idempotentHint": t.read_only,
                    "openWorldHint": false,
                },
            })
        }));
    }
    Ok(tools)
}

/// Runs an extension's explicitly declared tool when it has no HTTP route.
async fn call_extension(
    slug: &str,
    tool: &Tool,
    mut arguments: Value,
    audit: &ToolAudit<'_>,
) -> Value {
    if arguments.is_null() {
        arguments = json!({});
    }
    let outcome = async {
        if !db::extensions::is_enabled(slug).await? {
            return Err(ext::disabled(slug));
        }
        let caller = audit.caller.ok_or_else(internal)?;
        let host = laravel::container::resolve::<dyn Host>().await?;
        (tool.call)(host.into(), caller.into(), arguments.clone())
            .await
            .map_err(ApiError::from)
    }
    .await;
    let (status, body) = match &outcome {
        Ok(body) => (StatusCode::OK, body.clone()),
        Err(err) => (err.status(), err.body()),
    };
    let method = if tool.read_only {
        Method::GET
    } else {
        Method::POST
    };
    audit
        .record(
            tool.name,
            &method,
            &format!("/mcp/{}", tool.name),
            &arguments,
            (status, &body),
            None,
        )
        .await;
    match outcome {
        Ok(body) => tool_result(body.to_string(), false),
        Err(err) => error_result(&err),
    }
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
        "serverInfo": {"name": "Orbit Gateway", "version": env!("CARGO_PKG_VERSION")},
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
        let mut request = inner_request(operation, arguments)?;
        let caller = audit.caller.ok_or_else(internal)?;
        request.extensions_mut().insert(caller.clone());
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
        Ok(response) => {
            let status = response.status();
            match axum::body::to_bytes(response.into_body(), usize::MAX).await {
                Ok(body) => api_result(status, &body),
                Err(_) => error_result(&internal()),
            }
        }
        Err(err) => {
            audit.record_route_refusal(operation, arguments, &err).await;
            error_result(&err)
        }
    }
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
        let operation_id = arguments["id"]
            .as_str()
            .filter(|id| operation.name == "operation:show" && uuid::Uuid::parse_str(id).is_ok());
        let mut path = operation.path.clone();
        // A refusal before routing has no validated path parameters. Keep only the identifiers
        // the Activity contract allows from a refused MCP call.
        for param in path_parameters(&operation.path) {
            let value = match param {
                "id" => operation_id.map(str::to_owned),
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
        self.record(
            operation.name,
            &operation.method,
            &path,
            arguments,
            (error.status(), &error.body()),
            operation_id.map(|id| ("operation", id)),
        )
        .await;
    }

    async fn record(
        &self,
        command: &str,
        method: &Method,
        path: &str,
        arguments: &Value,
        (status, body): (StatusCode, &Value),
        target: Option<(&str, &str)>,
    ) {
        let arguments = if arguments.to_string().len() <= audit::LARGEST_RECORDED_BODY as usize {
            arguments
        } else {
            &Value::Null
        };
        let (query, input) = if *method == Method::GET {
            (arguments, &Value::Null)
        } else {
            (&Value::Null, arguments)
        };
        audit::Call {
            request_id: self.request_id,
            command,
            method,
            path,
            caller_node: self.caller.map(|caller| caller.node.clone()),
            caller_ip: self.peer.map(|peer| peer.0.ip().to_canonical().to_string()),
            target,
            parent_node: None,
            query,
            input,
            started: self.started,
            created_at: self.created_at,
        }
        .record(status, body)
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
    if let Ok(bytes) = axum::body::to_bytes(body, audit::LARGEST_RECORDED_BODY as usize).await
        && let Ok(request) = serde_json::from_slice::<RpcRequest>(&bytes)
        && request.method == "tools/call"
        && let Ok(params) = serde_json::from_value::<ToolParams>(request.params)
    {
        if let Some(operation) = route_tool(&params.name) {
            audit
                .record_route_refusal(operation, &params.arguments, &error)
                .await;
        } else if let Some((_, tool)) = extension_tool(&params.name) {
            let method = if tool.read_only {
                Method::GET
            } else {
                Method::POST
            };
            audit
                .record(
                    tool.name,
                    &method,
                    &format!("/mcp/{}", tool.name),
                    &params.arguments,
                    (error.status(), &error.body()),
                    None,
                )
                .await;
        }
    }
    let mut response = error.into_response();
    audit::set_request_id(response.headers_mut(), &request_id);
    response
}

/// The API request for a tool call: path parameters from their arguments, the rest as the query of a `GET` or the JSON
/// body of any other method.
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
    let mut path = operation.path.clone();
    for name in path_parameters(&operation.path) {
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
    let mut body = None;
    if operation.method == Method::GET {
        let mut pairs = Vec::new();
        for (key, value) in &rest {
            let text = match value {
                Value::Null => continue,
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                Value::Array(_) | Value::Object(_) => {
                    return Err(ApiError::validation(
                        key,
                        "must be a string, a number or a boolean",
                    ));
                }
            };
            pairs.push(format!("{}={}", encode(key), encode(&text)));
        }
        if !pairs.is_empty() {
            path = format!("{path}?{}", pairs.join("&"));
        }
    } else if operation.method != Method::DELETE || !rest.is_empty() {
        body = Some(Value::Object(rest).to_string());
    }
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
fn api_result(status: StatusCode, body: &Bytes) -> Value {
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
        let text = String::from_utf8_lossy(body);
        let text = if text.trim().is_empty() {
            format!("Done (HTTP {}).", status.as_u16())
        } else {
            text.into_owned()
        };
        return tool_result(text, false);
    };
    if status == StatusCode::ACCEPTED && json["data"].is_object() {
        let operation = json["data"].take();
        let after = &operation["poll_after_seconds"];
        let mut started = json!({
            "operation": operation,
            "poll": {"tool": "operation-show", "after_seconds": after},
        });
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

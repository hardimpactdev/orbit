//! `POST /mcp`: stateless JSON-RPC over HTTP with WireGuard identity and Gateway access.
//!
//! - `initialize` answers the client's protocol version when the Gateway speaks it, else the newest one.
//! - `tools/list` lists the core tools and the tools of every extension that is on. A disabled extension's tools leave
//!   the list.
//! - `tools/call` runs a tool. A disabled extension's tool is refused with 409 `extension.disabled` as an error result;
//!   an unknown tool is JSON-RPC error -32602. A result carries the API's JSON; an error result carries
//!   `{"status", "error": {...}}`, the API's error envelope with its HTTP status.
//! - A notification (no `id`) answers 202 with no body.
//!
//! Every tool always registers, whatever the switches say; only the list and the call check them.

use std::{net::SocketAddr, time::Instant};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::{container::Inject, routing::Router};
use orbit_extension::{Host, ToolCall};
use serde_json::{Value, json};

use crate::{
    AppState,
    access::Caller,
    api::{ApiError, ApiResult, audit, extensions as ext},
    db,
    extensions::registry,
};

const INSTRUCTIONS: &str = "You act as the node at your connection’s WireGuard address. An HTTP 403 peer.identity_unknown means the address belongs to no node. A 403 node_access.required means the caller lacks Gateway access.";

const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

pub fn routes(route: &mut Router) {
    route.post("/mcp", handle);
}

type CoreCall = fn(Value) -> BoxFuture<'static, ApiResult<Value>>;
type StateCall = fn(AppState, Value) -> BoxFuture<'static, ApiResult<Value>>;

enum Call {
    /// Answers the `data` of the API's body.
    Core(CoreCall),
    /// Answers the API's whole body, such as a page with its `meta`.
    CoreBody(CoreCall),
    /// Answers the `data` of the API's body; the call starts work, so it takes the Gateway's state.
    CoreState(StateCall),
    Extension(ToolCall),
}

/// One tool in the catalogue, with the extension it belongs to (`None` for core).
struct Entry {
    name: &'static str,
    description: &'static str,
    input_schema: Value,
    read_only: bool,
    extension: Option<&'static str>,
    call: Call,
}

fn slug_schema() -> Value {
    json!({
        "type": "object",
        "properties": {"extension": {"type": "string", "description": "The extension's slug."}},
        "required": ["extension"],
    })
}

fn slug_argument(arguments: &Value) -> ApiResult<String> {
    arguments["extension"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ApiError::validation("extension", "extension must be a string"))
}

/// The core tools and every extension's tools, in registration order.
fn catalogue() -> Vec<Entry> {
    let mut entries = vec![
        Entry {
            name: "extension-list",
            description: "List every extension with its description, dependencies and switch.",
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: true,
            extension: None,
            call: Call::Core(|_| Box::pin(ext::list())),
        },
        Entry {
            name: "extension-enable",
            description: "Turn one extension on. Refuses with extension.dependency_disabled while an extension it depends on is off.",
            input_schema: slug_schema(),
            read_only: false,
            extension: None,
            call: Call::Core(|arguments| {
                Box::pin(async move { ext::enable(&slug_argument(&arguments)?).await })
            }),
        },
        Entry {
            name: "extension-disable",
            description: "Turn one extension off; its data stays. Refuses with extension.required while an enabled extension depends on it.",
            input_schema: slug_schema(),
            read_only: false,
            extension: None,
            call: Call::Core(|arguments| {
                Box::pin(async move { ext::disable(&slug_argument(&arguments)?).await })
            }),
        },
        Entry {
            name: "activity-list",
            description: "List Activity records (one per API call) newest first: changes and failures, or reads too with include_reads. Filters: since, target_type with target_id, caller_node, command, status, request_id; limit (1-200, default 25) and cursor from meta.next_cursor.",
            input_schema: crate::api::activity::list_schema(),
            read_only: true,
            extension: None,
            call: Call::CoreBody(|arguments| Box::pin(crate::api::activity::list_tool(arguments))),
        },
        Entry {
            name: "activity-show",
            description: "Show one Activity record in full, with its request id, caller address and redacted properties.",
            input_schema: json!({
                "type": "object",
                "properties": {"activity": {"type": "integer", "minimum": 1, "description": "The Activity id from activity-list."}},
                "required": ["activity"],
            }),
            read_only: true,
            extension: None,
            call: Call::Core(|arguments| Box::pin(crate::api::activity::show_tool(arguments))),
        },
        Entry {
            name: "operation-list",
            description: "List Operations newest first with optional filters (node, kind, status) and cursor pagination (limit 1-200, default 50, cursor from meta.next_cursor). Rows omit input, result and progress; call operation-show with an id for the full record.",
            input_schema: crate::api::operations::list_schema(),
            read_only: true,
            extension: None,
            call: Call::CoreBody(|arguments| {
                Box::pin(crate::api::operations::list_tool(arguments))
            }),
        },
        Entry {
            name: "operation-show",
            description: "Show one Operation by UUID with its redacted compact public input, status, progress phases, result, error and poll_after_seconds backoff.",
            input_schema: crate::api::operations::show_schema(),
            read_only: true,
            extension: None,
            call: Call::Core(|arguments| Box::pin(crate::api::operations::show_tool(arguments))),
        },
        Entry {
            name: "websocket-sync",
            description: "Republish the WebSocket registry and prompt connected nodes to fetch it. Starts a websocket.sync Operation and keeps the current revision. Refuses with websocket.runtime_unavailable when no websocket node is online.",
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: false,
            extension: None,
            call: Call::CoreState(|state, _| Box::pin(crate::api::websockets::sync_tool(state))),
        },
    ];
    entries.extend(github_tools());
    for extension in registry().iter() {
        entries.extend(extension.tools().into_iter().map(|tool| Entry {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
            read_only: tool.read_only,
            extension: Some(extension.slug()),
            call: Call::Extension(tool.call),
        }));
    }
    entries
}

/// The GitHub App family. `github:app:adopt` is HTTP only, so an App key never lands in an MCP transcript; `register`,
/// `callback` and the webhook are a browser's and GitHub's.
fn github_tools() -> Vec<Entry> {
    use crate::api::github as gh;
    vec![
        Entry {
            name: "github-app-show",
            description: "Show the Gateway's GitHub App: name, slug, App ID, owner, settings page, whether a webhook secret is set, and the installations from the last sync (installations_status unknown, current or stale). Never shows the key or a token.",
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: true,
            extension: None,
            call: Call::Core(|_| Box::pin(gh::show_data())),
        },
        Entry {
            name: "github-app-install",
            description: "Without an App, start a registration and answer the URL the operator opens in a browser to create the App on GitHub (step register; gateway_url is the address the browser reaches the Gateway at, webhook_url the public https address GitHub delivers webhooks to). With an App, answer its install page on GitHub (step install).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The App name for a first registration; default orbit."},
                    "owner": {"type": "string", "description": "The GitHub organization that owns a first registration; default the operator's account."},
                    "gateway_url": {"type": "string", "description": "The Gateway address the operator's browser reaches, such as https://gateway.omega:8443. Required for a first registration."},
                    "webhook_url": {"type": "string", "description": "The public https URL GitHub sends the App's webhooks to (…/api/v1/github/webhook)."},
                },
                "additionalProperties": false,
            }),
            read_only: false,
            extension: None,
            call: Call::Core(|arguments| {
                Box::pin(async move {
                    let body = serde_json::from_value(arguments)
                        .map_err(|e| ApiError::validation("arguments", e.to_string()))?;
                    gh::install_data(body, None).await
                })
            }),
        },
        Entry {
            name: "github-app-sync",
            description: "Read the App's installations from GitHub now, store them and show the App. When GitHub fails the last list stays (github.unavailable).",
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: false,
            extension: None,
            call: Call::Core(|_| {
                Box::pin(async move {
                    let state = laravel::container::resolve::<crate::AppState>().await?;
                    gh::sync_data(&state.github_api).await
                })
            }),
        },
        Entry {
            name: "github-app-destroy",
            description: "Forget the GitHub App on this Gateway: its identity, key, webhook secret and installations. The App stays on GitHub; the answer's settings_url is where its owner deletes it.",
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: false,
            extension: None,
            call: Call::Core(|_| Box::pin(gh::destroy_data())),
        },
    ]
}

fn rpc_error(status: StatusCode, id: &Value, code: i64, message: &str) -> Response {
    (
        status,
        Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})),
    )
        .into_response()
}

fn rpc_result(id: &Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

fn error_result(error: &ApiError) -> Value {
    let mut body = error.body();
    body["status"] = json!(error.status().as_u16());
    tool_result(body.to_string(), true)
}

fn with_request_id(mut response: Response, request_id: &str) -> Response {
    audit::set_request_id(response.headers_mut(), request_id);
    response
}

/// The HTTP method and route that describe a core tool's work in Activity.
fn tool_route(name: &str) -> Option<(Method, &'static str)> {
    Some(match name {
        "extension-list" => (Method::GET, "/api/v1/extensions"),
        "extension-enable" => (Method::POST, "/api/v1/extensions/{extension}/enable"),
        "extension-disable" => (Method::POST, "/api/v1/extensions/{extension}/disable"),
        "activity-list" => (Method::GET, "/api/v1/activities"),
        "activity-show" => (Method::GET, "/api/v1/activities/{activity}"),
        "operation-list" => (Method::GET, "/api/v1/operations"),
        "operation-show" => (Method::GET, "/api/v1/operations/{id}"),
        "websocket-sync" => (Method::POST, "/api/v1/websocket-sync"),
        "github-app-show" => (Method::GET, "/api/v1/github/app"),
        "github-app-destroy" => (Method::DELETE, "/api/v1/github/app"),
        "github-app-install" => (Method::POST, "/api/v1/github/app/install"),
        "github-app-sync" => (Method::POST, "/api/v1/github/app/sync"),
        _ => return None,
    })
}

struct ToolAudit<'a> {
    entry: &'a Entry,
    arguments: &'a Value,
    request_id: &'a str,
    caller_node: Option<String>,
    caller_ip: Option<String>,
    started: Instant,
    created_at: chrono::DateTime<Utc>,
}

impl ToolAudit<'_> {
    async fn record(self, status: StatusCode, body: &Value) {
        let name = self.entry.name;
        let activity_id = self.arguments["activity"].as_i64().map(|id| id.to_string());
        let operation_id = self.arguments["id"]
            .as_str()
            .filter(|id| uuid::Uuid::parse_str(id).is_ok());
        let slug = self.arguments["extension"].as_str().filter(|slug| {
            !slug.is_empty()
                && slug
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        });
        let (method, command, path) = match tool_route(name) {
            Some((method, template)) => {
                let Some(command) = audit::command(&method, template) else {
                    tracing::error!(tool = name, "no command for MCP tool's HTTP route");
                    return;
                };
                let path = template
                    .replace("{activity}", activity_id.as_deref().unwrap_or("{activity}"))
                    .replace("{id}", operation_id.unwrap_or("{id}"))
                    .replace("{extension}", slug.unwrap_or("{extension}"));
                (method, command, path)
            }
            None => {
                let method = if self.entry.read_only {
                    Method::GET
                } else {
                    Method::POST
                };
                (method, name, format!("/mcp/{name}"))
            }
        };
        let (query, input) = if method == Method::GET {
            (self.arguments, &Value::Null)
        } else {
            (&Value::Null, self.arguments)
        };
        audit::Call {
            request_id: self.request_id,
            command,
            method: &method,
            path: &path,
            caller_node: self.caller_node,
            caller_ip: self.caller_ip,
            target: operation_id
                .filter(|_| name == "operation-show")
                .map(|id| ("operation", id)),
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

/// Records a recognized tool call refused before it reached the MCP handler.
pub(crate) async fn record_refusal(request: laravel::http::Request, error: ApiError) -> Response {
    let started = Instant::now();
    let created_at = Utc::now();
    let (caller_node, caller_ip) = audit::caller(&request);
    let request_id = audit::request_id(request.header(audit::REQUEST_ID_HEADER));
    let bytes = axum::body::to_bytes(
        request.into_http().into_body(),
        audit::LARGEST_RECORDED_BODY as usize,
    )
    .await;
    if let Ok(bytes) = bytes
        && let Ok(request) = serde_json::from_slice::<Value>(&bytes)
        && request["method"] == "tools/call"
        && let Some(name) = request["params"]["name"].as_str()
        && let Some(entry) = catalogue().into_iter().find(|e| e.name == name)
    {
        ToolAudit {
            entry: &entry,
            arguments: &request["params"]["arguments"],
            request_id: &request_id,
            caller_node,
            caller_ip,
            started,
            created_at,
        }
        .record(error.status(), &error.body())
        .await;
    }
    with_request_id(error.into_response(), &request_id)
}

async fn handle(
    state: Inject<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = audit::request_id(
        headers
            .get(audit::REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
    );
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return with_request_id(
            rpc_error(
                StatusCode::BAD_REQUEST,
                &Value::Null,
                -32700,
                "Parse error: Invalid JSON was received by the server.",
            ),
            &request_id,
        );
    };
    let Some(id) = request.get("id").filter(|id| !id.is_null()) else {
        return with_request_id(StatusCode::ACCEPTED.into_response(), &request_id);
    };
    let params = &request["params"];
    let response = match request["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or_default();
            let version = SUPPORTED_VERSIONS
                .iter()
                .find(|v| **v == requested)
                .unwrap_or(&SUPPORTED_VERSIONS[0]);
            rpc_result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "Orbit Gateway", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "tools/list" => match list().await {
            Ok(tools) => rpc_result(id, json!({ "tools": tools })),
            Err(err) => rpc_error(StatusCode::INTERNAL_SERVER_ERROR, id, -32603, &err.text()),
        },
        "tools/call" => call(&state, id, params, &request_id, &caller, peer.ip()).await,
        _ => rpc_error(StatusCode::NOT_FOUND, id, -32601, "Method not found."),
    };
    with_request_id(response, &request_id)
}

/// The tools of core and of every extension that is on.
async fn list() -> ApiResult<Vec<Value>> {
    let enabled = db::extensions::enabled().await?;
    Ok(catalogue()
        .into_iter()
        .filter(|e| {
            e.extension
                .is_none_or(|slug| enabled.iter().any(|on| on == slug))
        })
        .map(|e| {
            json!({
                "name": e.name,
                "description": e.description,
                "inputSchema": e.input_schema,
                "annotations": {"readOnlyHint": e.read_only},
            })
        })
        .collect())
}

async fn extension_call(call: &ToolCall, caller: &Caller, arguments: Value) -> ApiResult<Value> {
    let host = laravel::container::resolve::<dyn Host>().await?;
    call(host.into(), caller.into(), arguments)
        .await
        .map_err(ApiError::from)
}

async fn call(
    state: &AppState,
    id: &Value,
    params: &Value,
    request_id: &str,
    caller: &Caller,
    peer: std::net::IpAddr,
) -> Response {
    let started = Instant::now();
    let created_at = Utc::now();
    let name = params["name"].as_str().unwrap_or_default();
    let Some(entry) = catalogue().into_iter().find(|e| e.name == name) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            id,
            -32602,
            &format!(
                "Tool [{name}] not found. The Gateway's tool list may have changed since this client listed it: list the tools again, or reconnect the MCP server."
            ),
        );
    };
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let starts_operation = matches!(entry.call, Call::CoreState(_));
    let outcome = if let Some(slug) = entry.extension {
        match db::extensions::is_enabled(slug).await {
            Ok(true) => match &entry.call {
                Call::Extension(call) => extension_call(call, caller, arguments.clone()).await,
                _ => unreachable!("extension entries always use Call::Extension"),
            },
            Ok(false) => Err(ext::disabled(slug)),
            Err(err) => Err(ApiError::from(err)),
        }
    } else {
        match entry.call {
            Call::Core(call) => call(arguments.clone())
                .await
                .map(|data| json!({ "data": data })),
            Call::CoreBody(call) => call(arguments.clone()).await,
            Call::CoreState(call) => call(state.clone(), arguments.clone())
                .await
                .map(|data| json!({ "data": data })),
            Call::Extension(_) => unreachable!("extension entries have an extension slug"),
        }
    };
    let status = match &outcome {
        Ok(_) if starts_operation => StatusCode::ACCEPTED,
        Ok(_) => StatusCode::OK,
        Err(err) => err.status(),
    };
    let error_body;
    let body = match &outcome {
        Ok(body) => body,
        Err(err) => {
            error_body = err.body();
            &error_body
        }
    };
    ToolAudit {
        entry: &entry,
        arguments: if arguments.to_string().len() <= audit::LARGEST_RECORDED_BODY as usize {
            &arguments
        } else {
            &Value::Null
        },
        request_id,
        caller_node: Some(caller.node.clone()),
        caller_ip: Some(peer.to_canonical().to_string()),
        started,
        created_at,
    }
    .record(status, body)
    .await;
    rpc_result(
        id,
        match outcome {
            Ok(body) => tool_result(body.to_string(), false),
            Err(err) => error_result(&err),
        },
    )
}

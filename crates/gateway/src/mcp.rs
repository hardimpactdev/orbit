//! `POST /mcp`: the Gateway's MCP endpoint, stateless JSON-RPC over HTTP behind the bearer token.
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

use axum::{
    Json,
    body::Bytes,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures::future::BoxFuture;
use laravel::{container::Inject, routing::Router};
use orbit_extension::{Caller, ToolCall};
use serde_json::{Value, json};

use crate::{
    AppState,
    api::{ApiError, ApiResult, extensions as ext},
    db,
    extensions::registry,
};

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
        .ok_or_else(|| ApiError::validation("extension must be a string"))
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
            name: "websocket-sync",
            description: "Send the current WebSocket registry to every websocket node again and wait for each node's Reverb to report it, without a new revision or a restart. Starts a websocket.sync Operation; refuses with websocket.runtime_unavailable when no websocket node is online.",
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
                        .map_err(|e| ApiError::validation(e.to_string()))?;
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

async fn handle(
    state: Inject<AppState>,
    caller: Option<axum::Extension<Caller>>,
    body: Bytes,
) -> Response {
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            -32700,
            "Parse error: Invalid JSON was received by the server.",
        );
    };
    let Some(id) = request.get("id").filter(|id| !id.is_null()) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = &request["params"];
    match request["method"].as_str().unwrap_or_default() {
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
                }),
            )
        }
        "tools/list" => match list().await {
            Ok(tools) => rpc_result(id, json!({ "tools": tools })),
            Err(err) => rpc_error(StatusCode::INTERNAL_SERVER_ERROR, id, -32603, &err.text()),
        },
        "tools/call" => {
            call(
                &state,
                id,
                params,
                caller.map(|axum::Extension(caller)| caller),
            )
            .await
        }
        _ => rpc_error(StatusCode::NOT_FOUND, id, -32601, "Method not found."),
    }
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

/// Runs a tool. An extension's tool runs with the request's caller as [`Caller::current`].
async fn call(state: &AppState, id: &Value, params: &Value, caller: Option<Caller>) -> Response {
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
    if let Some(slug) = entry.extension {
        match db::extensions::is_enabled(slug).await {
            Ok(true) => {}
            Ok(false) => return rpc_result(id, error_result(&ext::disabled(slug))),
            Err(err) => return rpc_result(id, error_result(&ApiError::from(err))),
        }
    }
    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
    let outcome = match entry.call {
        Call::Core(call) => call(arguments).await.map(|data| json!({ "data": data })),
        Call::CoreBody(call) => call(arguments).await,
        Call::CoreState(call) => call(state.clone(), arguments)
            .await
            .map(|data| json!({ "data": data })),
        Call::Extension(call) => Caller::scope(caller, call(arguments))
            .await
            .map_err(ApiError::from),
    };
    rpc_result(
        id,
        match outcome {
            Ok(body) => tool_result(body.to_string(), false),
            Err(err) => error_result(&err),
        },
    )
}

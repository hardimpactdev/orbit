//! Records one Activity row per API call, as Orbit's `RecordCommandActivity` does: the command (the docs page title of
//! the matched route), the outcome, the error, the target, the Operation it started and the redacted input.
//!
//! - A failed call (status 400 or more) is always recorded, refused callers included.
//! - A successful read (`GET`, `HEAD`) is recorded once per command, caller address and path in each
//!   [`READ_SAMPLE_SECONDS`](crate::db::activities::READ_SAMPLE_SECONDS) window, and never for `activity:*`.
//! - Every call echoes its request id in `X-Orbit-Request-Id`: the caller's when it sent a UUID, else a new one.
//!
//! Ported from the old Rust Gateway's `read_audit.rs` and the PHP Gateway's `RecordCommandActivity`, with the
//! sanitizer from `orbit-redact`.

use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderValue, Method};
use chrono::Utc;
use laravel::http::{Next, Request, middleware};
use serde_json::{Map, Value, json};

use crate::db::{self, activities::NewActivity};

include!(concat!(env!("OUT_DIR"), "/commands.rs"));

/// The header that carries a request's id, both ways.
pub const REQUEST_ID_HEADER: &str = "x-orbit-request-id";

/// A request body larger than this is not read into the row's properties.
const LARGEST_RECORDED_BODY: u64 = 64 * 1024;

/// Route parameters that name a call's target, with the target kind. The first one in the path wins.
const TARGET_PARAMS: &[(&str, &str)] = &[
    ("node", "node"),
    ("serving_node_id", "node"),
    ("instance", "instance"),
    ("process", "process"),
    ("route", "route"),
    ("project", "project"),
    ("database", "database_connection"),
    ("database_connection", "database_connection"),
    ("server", "database_server"),
    ("database_server", "database_server"),
    ("app", "websocket_app"),
    ("websocket_app", "websocket_app"),
    ("schedule", "schedule"),
    ("tool", "tool"),
    ("firewall_rule", "firewall_rule"),
    ("operation", "operation"),
    ("id", "operation"),
];

/// `/api/v1/nodes/{node}` -> `/api/v1/nodes/{}`, as the command table keys paths.
fn normalize(uri: &str) -> String {
    uri.split('/')
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "{}"
            } else {
                s
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The command a route runs, such as `route:create`.
pub fn command(method: &Method, uri: &str) -> Option<&'static str> {
    let method = if method == Method::HEAD {
        "GET"
    } else {
        method.as_str()
    };
    let path = normalize(uri);
    COMMANDS
        .iter()
        .find(|(m, p, _)| *m == method && *p == path)
        .map(|(_, _, command)| *command)
}

/// The caller's request id when it is a UUID, else a new one.
pub(crate) fn request_id(sent: Option<&str>) -> String {
    sent.and_then(|s| uuid::Uuid::parse_str(s).ok())
        .filter(|u| !u.is_nil())
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), |u| u.to_string())
}

/// The input with secret keys' values replaced and secret-looking text redacted, using the shared
/// key sanitizer ([`crate::redact::sanitize`]).
pub use crate::redact::sanitize;

fn query_map(query: Option<&str>) -> Value {
    let map: Map<String, Value> = query
        .unwrap_or_default()
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (k.to_owned(), json!(v))
        })
        .collect();
    Value::Object(map)
}

/// The node a target lives on, for the Activity's `target_node`.
async fn target_node(kind: &str, id: &str) -> db::Result<Option<String>> {
    let query = match kind {
        "node" => return Ok(Some(id.to_owned())),
        "instance" => "SELECT node FROM instances WHERE CAST(id AS TEXT) = ?1",
        "process" => "SELECT node FROM processes WHERE CAST(id AS TEXT) = ?1",
        "route" => "SELECT node FROM routes WHERE CAST(id AS TEXT) = ?1",
        "firewall_rule" => "SELECT node FROM firewall_rules WHERE CAST(id AS TEXT) = ?1",
        "operation" => "SELECT node FROM operations WHERE id = ?1",
        _ => return Ok(None),
    };
    db::sql(query)?.bind(id).scalar::<String>().await
}

#[middleware]
pub async fn record_activity(request: Request, next: Next) -> laravel::http::Response {
    let started = Instant::now();
    let created_at = Utc::now();
    let caller_ip = Some(request.ip().to_string());
    let caller_node = request
        .extension::<crate::access::Caller>()
        .map(|caller| caller.node.clone());
    let request_id = request_id(request.header(REQUEST_ID_HEADER));
    let route = request
        .current_route()
        .map(|r| (r.uri().to_owned(), r.params().to_vec()));
    let mut http = request.into_http();
    let method = http.method().clone();
    let path = http.uri().path().to_owned();
    let query = query_map(http.uri().query());
    let small = http
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n <= LARGEST_RECORDED_BODY);
    let mut input = Value::Null;
    if small {
        let body = std::mem::take(http.body_mut());
        let bytes = axum::body::to_bytes(body, LARGEST_RECORDED_BODY as usize)
            .await
            .unwrap_or_default();
        input = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        *http.body_mut() = Body::from(bytes);
    }

    let mut response = next.run(Request::from_http(http)).await.into_http();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    let Some((uri, params)) = route else {
        return laravel::http::Response::from_http(response);
    };
    let Some(command) = command(&method, &uri) else {
        tracing::warn!(%uri, "no command for this route, so no Activity; add its docs page");
        return laravel::http::Response::from_http(response);
    };
    let status = response.status();
    let read = method == Method::GET || method == Method::HEAD;
    if status.as_u16() < 400 && read && command.starts_with("activity:") {
        return laravel::http::Response::from_http(response);
    }

    // The body is read only when the row needs it: the error, or the Operation a start answered with.
    let mut body = Value::Null;
    if status.as_u16() >= 400 || status == axum::http::StatusCode::ACCEPTED {
        let (parts, stream) = response.into_parts();
        let bytes = axum::body::to_bytes(stream, usize::MAX)
            .await
            .unwrap_or_default();
        body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        response = axum::http::Response::from_parts(parts, Body::from(bytes));
    }

    let record = async {
        if status.as_u16() < 400
            && read
            && db::activities::read_sampled(command, caller_ip.as_deref(), &path, created_at)
                .await?
        {
            return Ok(());
        }
        let target = params.iter().find_map(|(name, value)| {
            TARGET_PARAMS
                .iter()
                .find(|(param, _)| param == name)
                .map(|(_, kind)| ((*kind).to_owned(), value.clone()))
        });
        let mut node = match &target {
            Some((kind, id)) => target_node(kind, id).await?,
            None => None,
        };
        let operation_id = (status == axum::http::StatusCode::ACCEPTED)
            .then(|| body["data"]["id"].as_str().map(str::to_owned))
            .flatten();
        if node.is_none() && operation_id.is_some() {
            node = body["data"]["node"].as_str().map(str::to_owned);
        }
        let error = &body["error"];
        db::activities::insert(&NewActivity {
            request_id: request_id.clone(),
            command: command.to_owned(),
            method: method.as_str().to_owned(),
            path: path.clone(),
            status: if status.as_u16() < 400 {
                "succeeded"
            } else {
                "failed"
            },
            http_status: status.as_u16(),
            error_code: error["code"].as_str().map(str::to_owned),
            message: error["message"].as_str().map(orbit_redact::redact_text),
            caller_node,
            caller_ip: caller_ip.clone(),
            target_node: node,
            target_type: target.as_ref().map(|(kind, _)| kind.clone()),
            target_id: target.map(|(_, id)| id),
            operation_id,
            duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            properties: json!({
                "method": method.as_str(),
                "path": path,
                "query": sanitize(&query),
                "input": sanitize(&input),
            }),
            created_at,
        })
        .await
        .map(|_| ())
    };
    // A lost Activity row never fails the call it describes.
    if let Err(err) = record.await {
        tracing::error!(%err, command, "record Activity");
    }
    laravel::http::Response::from_http(response)
}

/// One audited MCP `tools/call` invocation.
pub(crate) struct McpCall<'a> {
    pub request_id: &'a str,
    pub command: &'a str,
    pub tool: &'a str,
    pub read_only: bool,
    pub path: &'a str,
    pub caller: &'a crate::access::Caller,
    pub caller_ip: Option<&'a str>,
    pub arguments: &'a Value,
    pub target: Option<(&'a str, &'a str)>,
    pub outcome: &'a Result<Value, super::ApiError>,
    pub http_status: u16,
    pub duration_ms: i64,
    pub created_at: chrono::DateTime<Utc>,
}

/// Records one Activity row for an MCP `tools/call`, applying the same read-sampling, `activity:*`
/// exemption, error recording, target resolution and secret redaction as HTTP [`record_activity`].
pub(crate) async fn record_mcp(call: McpCall<'_>) {
    if call.outcome.is_ok() && call.read_only && call.command.starts_with("activity:") {
        return;
    }
    let method = if call.read_only { "GET" } else { "POST" };
    let record = async {
        if call.outcome.is_ok()
            && call.read_only
            && db::activities::read_sampled(
                call.command,
                call.caller_ip,
                call.path,
                call.created_at,
            )
            .await?
        {
            return Ok(());
        }
        let mut node = match call.target {
            Some((kind, id)) => target_node(kind, id).await?,
            None => None,
        };
        let (status, error_code, message, operation_id) = match call.outcome {
            Ok(body) => {
                let op_id = (call.http_status == axum::http::StatusCode::ACCEPTED.as_u16())
                    .then(|| body["data"]["id"].as_str().map(str::to_owned))
                    .flatten();
                if node.is_none()
                    && (op_id.is_some() || matches!(call.target, Some(("operation", _))))
                {
                    node = body["data"]["node"].as_str().map(str::to_owned);
                }
                ("succeeded", None, None, op_id)
            }
            Err(err) => {
                let body = err.body();
                let error = &body["error"];
                (
                    "failed",
                    error["code"].as_str().map(str::to_owned),
                    error["message"].as_str().map(orbit_redact::redact_text),
                    None,
                )
            }
        };
        db::activities::insert(&NewActivity {
            request_id: call.request_id.to_owned(),
            command: call.command.to_owned(),
            method: method.to_owned(),
            path: call.path.to_owned(),
            status,
            http_status: call.http_status,
            error_code,
            message,
            caller_node: Some(call.caller.node.clone()),
            caller_ip: call.caller_ip.map(str::to_owned),
            target_node: node,
            target_type: call.target.map(|(kind, _)| kind.to_owned()),
            target_id: call.target.map(|(_, id)| id.to_owned()),
            operation_id,
            duration_ms: call.duration_ms,
            properties: json!({
                "transport": "mcp",
                "tool": call.tool,
                "method": method,
                "path": call.path,
                "input": sanitize(call.arguments),
            }),
            created_at: call.created_at,
        })
        .await
        .map(|_| ())
    };
    if let Err(err) = record.await {
        tracing::error!(%err, command = call.command, tool = call.tool, "record MCP Activity");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_come_from_the_docs_page_titles() {
        assert_eq!(
            command(&Method::GET, "/api/v1/activities"),
            Some("activity:list")
        );
        assert_eq!(
            command(&Method::POST, "/api/v1/projects/{project}/setup-steps"),
            Some("instance:setup-step:create")
        );
        assert_eq!(
            command(&Method::HEAD, "/api/v1/nodes/{name}"),
            Some("node:show")
        );
        assert_eq!(command(&Method::GET, "/api/v1/nope"), None);
    }

    #[test]
    fn sanitize_drops_secret_values_and_redacts_text() {
        let input = json!({
            "name": "web",
            "public_key": "ssh-ed25519 AAAA",
            "environment": {"API_KEY": "hunter2"},
            "password": "hunter2",
            "apiKey": "hunter2",
            "command": ["sh", "-c", "curl -H 'Authorization: Bearer abcdefgh12345678' x"],
        });
        let out = sanitize(&input);
        let text = out.to_string();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("abcdefgh12345678"), "{text}");
        assert_eq!(out["name"], "web");
        assert_eq!(out["public_key"], "ssh-ed25519 AAAA");
        assert_eq!(out["apiKey"], "[REDACTED]");
    }

    #[test]
    fn a_request_id_is_the_callers_uuid_or_a_new_one() {
        let sent = "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81";
        assert_eq!(request_id(Some(sent)), sent);
        assert_ne!(request_id(Some("nope")), "nope");
        assert!(uuid::Uuid::parse_str(&request_id(None)).is_ok());
    }
}

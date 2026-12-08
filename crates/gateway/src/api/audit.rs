//! Records the outcome and approved request metadata of HTTP commands and MCP tool calls.

use std::{collections::BTreeMap, net::SocketAddr, time::Instant};

use axum::{
    body::Body,
    extract::{ConnectInfo, Query},
    http::{HeaderValue, Method, StatusCode},
    response::IntoResponse,
};
use chrono::{DateTime, Utc};
use laravel::http::{Next, Request, middleware};
use serde_json::{Map, Value, json};

use crate::db::{self, activities::NewActivity};

use super::ApiError;

include!(concat!(env!("OUT_DIR"), "/commands.rs"));

/// The header that carries a request's id, both ways.
pub const REQUEST_ID_HEADER: &str = "x-orbit-request-id";

/// A request body larger than this is not read into the row's properties.
pub(crate) const LARGEST_RECORDED_BODY: u64 = 64 * 1024;

/// Route parameters that identify an Activity target.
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

/// Approved scalar request fields, shared by capture and scrubbing.
const INPUT_FIELDS: &[(&str, &[&str])] = &[
    ("node:add", &["name", "platform"]),
    ("node:update", &["name", "platform"]),
    ("node:action", &["kind"]),
    ("node:role:add", &["role"]),
    ("node:role:remove", &["purge_data"]),
    (
        "firewall-rule:create",
        &["port", "protocol", "source", "action"],
    ),
    (
        "process:create",
        &["target_type", "target_id", "name", "runtime", "start"],
    ),
    ("process:update", &["runtime"]),
    (
        "schedule:create",
        &[
            "target_type",
            "target_id",
            "name",
            "calendar",
            "start",
            "timeout_seconds",
        ],
    ),
    ("project:schedule:create", &["name"]),
    ("project:schedule:update", &["name"]),
    ("instance:setup-step:create", &["name", "timeout_seconds"]),
    ("instance:setup-step:update", &["timeout_seconds"]),
    (
        "instance:teardown-step:create",
        &["name", "timeout_seconds"],
    ),
    ("instance:teardown-step:update", &["timeout_seconds"]),
    (
        "project:dev-deploy-step:create",
        &["name", "required", "timeout_seconds"],
    ),
    (
        "project:dev-deploy-step:update",
        &["required", "timeout_seconds"],
    ),
    (
        "instance:deploy-step:create",
        &["name", "phase", "required", "timeout_seconds"],
    ),
    (
        "instance:deploy-step:update",
        &["phase", "required", "timeout_seconds"],
    ),
    ("database:create", &["slug", "server", "instance_id"]),
    ("database:user:create", &["username", "read_only"]),
    ("github:app:install", &["name", "owner"]),
];

const QUERY_FIELDS: &[(&str, &[&str])] = &[
    (
        "activity:list",
        &[
            "limit",
            "cursor",
            "since",
            "target_type",
            "target_id",
            "caller_node",
            "command",
            "status",
            "request_id",
            "include_reads",
        ],
    ),
    (
        "operation:list",
        &["limit", "cursor", "node", "kind", "status"],
    ),
];

fn input_fields(command: &str) -> &'static [&'static str] {
    // SQL, environment updates, arbitrary payloads, and new commands keep no input by default.
    approved_fields(INPUT_FIELDS, command)
}

fn query_fields(command: &str) -> &'static [&'static str] {
    approved_fields(QUERY_FIELDS, command)
}

fn approved_fields(fields: &'static [(&str, &[&str])], command: &str) -> &'static [&'static str] {
    fields
        .iter()
        .find(|(name, _)| *name == command)
        .map_or(&[], |(_, fields)| fields)
}

fn selected_fields(value: &Value, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|field| {
            let value = match value.get(field)? {
                Value::String(s) => json!(orbit_redact::redact_text(s)),
                v @ (Value::Bool(_) | Value::Number(_)) => v.clone(),
                _ => return None,
            };
            Some(((*field).to_owned(), value))
        })
        .collect()
}

/// Apply the same rules at capture and when scrubbing stored rows.
pub(crate) fn properties(
    command: &str,
    method: &str,
    path: &str,
    query: &Value,
    input: &Value,
) -> Value {
    let query: Map<String, Value> = selected_fields(query, query_fields(command))
        .into_iter()
        .map(|(key, value)| {
            let text = match value {
                Value::String(text) => text,
                scalar => scalar.to_string(),
            };
            (key, Value::String(text))
        })
        .collect();
    let input = selected_fields(input, input_fields(command));
    let input = (!input.is_empty()).then_some(input);
    json!({"method": method, "path": path, "query": query, "input": input})
}

/// Write handlers and extension tools may include raw payloads in errors. Keep their stable error codes.
pub(crate) fn error_message(command: &str, method: &str, message: Option<&str>) -> Option<String> {
    if matches!(method, "GET" | "HEAD")
        && COMMANDS
            .iter()
            .any(|(m, _, c)| *m == "GET" && *c == command)
    {
        message.map(orbit_redact::redact_text)
    } else {
        None
    }
}

fn target(uri: &str, params: &[(String, String)]) -> Option<(&'static str, String)> {
    // Project-scoped definitions have local names, so their globally identifiable target is the Project.
    let project_definition = uri.starts_with("/api/v1/projects/{project}/");
    uri.rsplit('/')
        .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
        .filter(|name| !project_definition || *name == "project")
        .find_map(|name| {
            let (_, kind) = TARGET_PARAMS.iter().find(|(param, _)| *param == name)?;
            let (_, id) = params.iter().find(|(param, _)| param == name)?;
            Some((*kind, id.clone()))
        })
}

pub(crate) fn caller(request: &Request) -> (Option<String>, Option<String>) {
    let node = request
        .extension::<crate::access::Caller>()
        .map(|caller| caller.node.clone());
    let ip = request
        .extension::<ConnectInfo<SocketAddr>>()
        .map(|peer| peer.0.ip().to_canonical().to_string());
    (node, ip)
}

pub(crate) fn set_request_id(headers: &mut axum::http::HeaderMap, request_id: &str) {
    if let Ok(value) = HeaderValue::from_str(request_id) {
        headers.insert(REQUEST_ID_HEADER, value);
    }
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
        "tool" => {
            let Ok(id) = id.parse::<i64>() else {
                return Ok(None);
            };
            return db::sql("SELECT node FROM tools WHERE id = ?1")?
                .bind(id)
                .scalar::<String>()
                .await;
        }
        "database_server" => "SELECT node FROM database_servers WHERE slug = ?1",
        "database_connection" => {
            "SELECT s.node FROM database_connections AS c
             JOIN database_servers AS s ON s.id = c.server_id WHERE c.slug = ?1"
        }
        "schedule" => {
            "SELECT i.node FROM schedules AS s
             JOIN instances AS i ON i.id = s.instance_id WHERE s.id = ?1"
        }
        _ => return Ok(None),
    };
    db::sql(query)?.bind(id).scalar::<String>().await
}

/// The metadata shared by HTTP calls and their MCP equivalents.
pub(crate) struct Call<'a> {
    pub request_id: &'a str,
    pub command: &'a str,
    pub method: &'a Method,
    pub path: &'a str,
    pub caller_node: Option<String>,
    pub caller_ip: Option<String>,
    pub target: Option<(&'a str, &'a str)>,
    pub parent_node: Option<String>,
    pub query: &'a Value,
    pub input: &'a Value,
    pub started: Instant,
    pub created_at: DateTime<Utc>,
}

impl Call<'_> {
    pub(crate) async fn record(self, status: StatusCode, body: &Value) {
        let command = self.command;
        if let Err(err) = self.insert(status, body).await {
            tracing::error!(%err, command, "record Activity");
        }
    }

    async fn insert(self, status: StatusCode, body: &Value) -> db::Result<()> {
        let failed = status.as_u16() >= 400;
        if !failed
            && matches!(*self.method, Method::GET | Method::HEAD)
            && (self.command.starts_with("activity:")
                || db::activities::read_sampled(
                    self.command,
                    self.caller_ip.as_deref(),
                    self.path,
                    self.created_at,
                )
                .await?)
        {
            return Ok(());
        }
        let operation_id = if status == StatusCode::ACCEPTED {
            body["data"]["id"].as_str().map(str::to_owned)
        } else {
            None
        };
        let node = match self.target {
            Some((kind, id)) if self.parent_node.is_none() => target_node(kind, id).await?,
            _ => self.parent_node,
        };
        let target_node = node.or_else(|| {
            operation_id.as_ref()?;
            body["data"]["node"].as_str().map(str::to_owned)
        });
        let error = &body["error"];
        let method = self.method.as_str();
        db::activities::insert(&NewActivity {
            request_id: self.request_id.to_owned(),
            command: self.command.to_owned(),
            method: method.to_owned(),
            path: self.path.to_owned(),
            status: if failed { "failed" } else { "succeeded" },
            http_status: status.as_u16(),
            error_code: error["code"].as_str().map(str::to_owned),
            message: error_message(self.command, method, error["message"].as_str()),
            caller_node: self.caller_node,
            caller_ip: self.caller_ip,
            target_node,
            target_type: self.target.map(|(kind, _)| kind.to_owned()),
            target_id: self.target.map(|(_, id)| id.to_owned()),
            operation_id,
            duration_ms: i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX),
            properties: properties(self.command, method, self.path, self.query, self.input),
            created_at: self.created_at,
        })
        .await?;
        Ok(())
    }
}

#[middleware]
pub async fn record_activity(request: Request, next: Next) -> laravel::http::Response {
    let started = Instant::now();
    let created_at = Utc::now();
    let (caller_node, caller_ip) = caller(&request);
    let request_id = request_id(request.header(REQUEST_ID_HEADER));
    let route = request
        .current_route()
        .map(|r| (r.uri().to_owned(), r.params().to_vec()));
    let mut http = request.into_http();
    let method = http.method().clone();
    let path = http.uri().path().to_owned();
    let command = route.as_ref().and_then(|(uri, _)| command(&method, uri));
    let mut input = Value::Null;
    let mut query = Value::Null;
    let mut body_error = None;
    if let Some(command) = command {
        if !query_fields(command).is_empty() {
            query = Query::<BTreeMap<String, String>>::try_from_uri(http.uri())
                .map_or(Value::Null, |Query(query)| json!(query));
        }
        let small = http
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
            .is_some_and(|n| n <= LARGEST_RECORDED_BODY);
        if small && !input_fields(command).is_empty() {
            let body = std::mem::take(http.body_mut());
            match axum::body::to_bytes(body, LARGEST_RECORDED_BODY as usize).await {
                Ok(bytes) => {
                    input = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                    *http.body_mut() = Body::from(bytes);
                }
                Err(_) => {
                    body_error = Some(ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "bad_request",
                        "Could not read the request body.",
                    ));
                }
            }
        }
    }

    let mut response = match body_error {
        Some(error) => error.into_response(),
        None => next.run(Request::from_http(http)).await.into_http(),
    };
    set_request_id(response.headers_mut(), &request_id);
    let (Some((uri, params)), Some(command)) = (route, command) else {
        return laravel::http::Response::from_http(response);
    };
    let status = response.status();
    let mut body = Value::Null;
    if status.as_u16() >= 400 || status == StatusCode::ACCEPTED {
        let (parts, stream) = response.into_parts();
        let bytes = axum::body::to_bytes(stream, usize::MAX)
            .await
            .unwrap_or_default();
        body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        response = axum::http::Response::from_parts(parts, Body::from(bytes));
    }

    let target = target(&uri, &params);
    let parent_node = params.into_iter().find_map(|(name, value)| {
        matches!(name.as_str(), "node" | "serving_node_id").then_some(value)
    });
    Call {
        request_id: &request_id,
        command,
        method: &method,
        path: &path,
        caller_node,
        caller_ip,
        target: target.as_ref().map(|(kind, id)| (*kind, id.as_str())),
        parent_node,
        query: &query,
        input: &input,
        started,
        created_at,
    }
    .record(status, &body)
    .await;
    laravel::http::Response::from_http(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_allowlists_only_name_known_commands() {
        let unknown: Vec<_> = INPUT_FIELDS
            .iter()
            .chain(QUERY_FIELDS)
            .filter(|(name, _)| !COMMANDS.iter().any(|(_, _, command)| command == name))
            .map(|(name, _)| name)
            .collect();
        assert!(unknown.is_empty(), "unknown Activity commands: {unknown:?}");
    }

    fn openapi_ref<'a>(spec: &'a Value, value: &'a Value) -> &'a Value {
        match value["$ref"].as_str() {
            Some(reference) => spec.pointer(reference.strip_prefix('#').unwrap()).unwrap(),
            None => value,
        }
    }

    #[test]
    fn activity_allowlists_only_name_documented_request_fields() {
        let spec: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/openapi.json"
        )))
        .unwrap();
        let mut missing = Vec::new();
        for (path, item) in spec["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                let Ok(method) = method.to_ascii_uppercase().parse::<Method>() else {
                    continue;
                };
                let Some(command) = command(&method, path) else {
                    continue;
                };
                let body = openapi_ref(&spec, &operation["requestBody"]);
                let schema = openapi_ref(&spec, &body["content"]["application/json"]["schema"]);
                for field in input_fields(command) {
                    if schema["properties"].get(field).is_none() {
                        missing.push(format!("{command} body field {field}"));
                    }
                }
                let query = [&item["parameters"], &operation["parameters"]]
                    .into_iter()
                    .filter_map(Value::as_array)
                    .flatten()
                    .map(|param| openapi_ref(&spec, param))
                    .filter(|param| param["in"] == "query")
                    .filter_map(|param| param["name"].as_str())
                    .collect::<Vec<_>>();
                for field in query_fields(command) {
                    if !query.contains(field) {
                        missing.push(format!("{command} query field {field}"));
                    }
                }
            }
        }
        assert!(
            missing.is_empty(),
            "undocumented Activity fields: {missing:?}"
        );
    }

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
        let out = crate::redact::sanitize(&input);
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

//! Records one Activity row per API call, as Orbit's `RecordCommandActivity` does: the command (the docs page title of
//! the matched route), the outcome, the error, the target, the Operation it started and the redacted input.
//!
//! - A failed call (status 400 or more) is always recorded, a refused token included.
//! - A successful read (`GET`, `HEAD`) is recorded once per command, caller address and path in each
//!   [`READ_SAMPLE_SECONDS`](crate::db::activities::READ_SAMPLE_SECONDS) window, and never for `activity:*`.
//! - Every call echoes its request id in `X-Orbit-Request-Id`: the caller's when it sent a UUID, else a new one.
//! - The input keeps no SQL, command or schedule spec ([`INPUT_RULES`], [`COMMAND_FIELDS`]).
//! - An MCP tool call records through [`record`] as the inner request of its route (`crate::mcp`).
//!
//! Ported from the old Rust Gateway's `read_audit.rs` and the PHP Gateway's `RecordCommandActivity` (with its
//! per-command input rules and `DatabaseActivityRedaction`), with the sanitizer from `orbit-redact`. Left out: the
//! WireGuard peer and node access checks (the bearer token stands for them) and PHP's per-field input validation.

use std::time::Instant;

use axum::body::Body;
use axum::http::{HeaderValue, Method, StatusCode};
use chrono::{DateTime, Utc};
use laravel::http::{Next, Request, middleware};
use serde_json::{Map, Value, json};

use crate::db::{self, activities::NewActivity};

include!(concat!(env!("OUT_DIR"), "/commands.rs"));

/// The header that carries a request's id, both ways.
pub const REQUEST_ID_HEADER: &str = "x-orbit-request-id";

/// A request body larger than this is not read into the row's properties.
const LARGEST_RECORDED_BODY: u64 = 64 * 1024;

/// Route parameters that name a call's target, with the target kind. The most specific one, the last in the path,
/// wins, as Orbit's bound route model does: `/nodes/{node}/firewall-rules/{firewall_rule}` targets the firewall rule.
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

/// A Project's own definitions (`/projects/{project}/processes/{process}`, its schedules and steps) are named within
/// the Project, so their calls target the Project.
const PROJECT_SCOPE: &str = "/api/v1/projects/{project}/";

/// What a call's Activity keeps of its input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// Nothing: the whole input may hold a secret, such as SQL or an `.env` value.
    None,
    /// The sanitized input without these fields, which hold commands the records keep encrypted.
    Without(&'static [&'static str]),
}

/// Fields that run or describe commands and SQL. They can carry credentials whatever their name, so no command keeps
/// them, including one added later without a rule below.
const COMMAND_FIELDS: &[&str] = &["sql", "command", "spec", "script"];

/// Per-command input rules, ported from Orbit's `RecordCommandActivity::activityInput` and `DatabaseActivityRedaction`.
/// A command not listed keeps its sanitized input without [`COMMAND_FIELDS`].
const INPUT_RULES: &[(&str, Input)] = &[
    // SQL can hold credentials even when its field name is not secret.
    ("database:query", Input::None),
    ("env:update", Input::None),
    ("instance:setup-step:create", Input::Without(&["command"])),
    ("instance:setup-step:update", Input::Without(&["command"])),
    (
        "instance:teardown-step:create",
        Input::Without(&["command"]),
    ),
    (
        "instance:teardown-step:update",
        Input::Without(&["command"]),
    ),
    (
        "project:dev-deploy-step:create",
        Input::Without(&["command"]),
    ),
    (
        "project:dev-deploy-step:update",
        Input::Without(&["command"]),
    ),
    ("instance:deploy:step:create", Input::Without(&["command"])),
    ("instance:deploy:step:update", Input::Without(&["command"])),
    ("schedule:create", Input::Without(&["command"])),
    (
        "project:schedule:create",
        Input::Without(&["spec", "command"]),
    ),
    (
        "project:schedule:update",
        Input::Without(&["spec", "command"]),
    ),
];

/// The input a command's Activity keeps: sanitized, with its rule's fields and every [`COMMAND_FIELDS`] dropped.
fn recorded_input(command: &str, input: &Value) -> Value {
    let rule = INPUT_RULES
        .iter()
        .find(|(c, _)| *c == command)
        .map_or(Input::Without(&[]), |(_, rule)| *rule);
    let Input::Without(fields) = rule else {
        return Value::Null;
    };
    let mut input = sanitize(input);
    if let Value::Object(map) = &mut input {
        map.retain(|k, _| !fields.contains(&k.as_str()));
    }
    drop_command_fields(&mut input);
    input
}

/// Removes every [`COMMAND_FIELDS`] key, at any depth.
fn drop_command_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|k, _| !COMMAND_FIELDS.contains(&k.as_str()));
            map.values_mut().for_each(drop_command_fields);
        }
        Value::Array(items) => items.iter_mut().for_each(drop_command_fields),
        _ => {}
    }
}

/// The target a route's parameters name: the most specific (last) one, or the Project for a Project's definitions.
fn target(uri: &str, params: &[(String, String)]) -> Option<(&'static str, String)> {
    let project_scoped = uri.starts_with(PROJECT_SCOPE);
    params
        .iter()
        .rev()
        .filter(|(name, _)| !project_scoped || name == "project")
        .find_map(|(name, value)| {
            TARGET_PARAMS
                .iter()
                .find(|(param, _)| param == name)
                .map(|(_, kind)| (*kind, value.clone()))
        })
}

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
fn request_id(sent: Option<&str>) -> String {
    sent.and_then(|s| uuid::Uuid::parse_str(s).ok())
        .filter(|u| !u.is_nil())
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), |u| u.to_string())
}

/// Whether a key's value is a secret or may hold one. Such values never reach a row.
fn secret_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "password",
        "secret",
        "token",
        "key",
        "credential",
        "env",
        "seed",
        "private",
        "auth",
        "value",
        "cookie",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// The input with secret keys' values replaced and secret-looking text redacted.
pub fn sanitize(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if secret_key(k) {
                        json!(orbit_redact::REDACTED)
                    } else {
                        sanitize(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize).collect()),
        Value::String(s) => Value::String(orbit_redact::redact_text(s)),
        other => other.clone(),
    }
}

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

/// One API call as its Activity row sees it, whether it came over HTTP or as an MCP tool.
pub(crate) struct Call {
    pub request_id: String,
    pub started: Instant,
    pub created_at: DateTime<Utc>,
    pub caller_ip: Option<String>,
    pub method: Method,
    /// The request path, such as `/api/v1/nodes/n1`.
    pub path: String,
    pub query: Value,
    pub input: Value,
}

impl Call {
    /// A call that starts now, with a new request id.
    pub(crate) fn start(caller_ip: Option<String>, method: Method, path: String) -> Self {
        Self {
            request_id: request_id(None),
            started: Instant::now(),
            created_at: Utc::now(),
            caller_ip,
            method,
            path,
            query: json!({}),
            input: Value::Null,
        }
    }

    fn is_read(&self) -> bool {
        self.method == Method::GET || self.method == Method::HEAD
    }
}

/// Whether a call's Activity row needs its answer's body: to keep its error, or the Operation it started.
pub(crate) fn needs_body(status: StatusCode) -> bool {
    status.as_u16() >= 400 || status == StatusCode::ACCEPTED
}

/// Records `call`'s Activity row. `route` is the matched route and its parameters, `None` for a call that has none
/// (an extension's MCP tool). `body` is the answer's JSON when [`needs_body`] asked for it. A successful read of
/// `activity:*` is never recorded, and other successful reads are sampled. A lost row never fails the call it
/// describes, so an error is only logged.
pub(crate) async fn record(
    call: &Call,
    command: &str,
    route: Option<(&str, &[(String, String)])>,
    status: StatusCode,
    body: &Value,
) {
    let succeeded = status.as_u16() < 400;
    if succeeded && call.is_read() && command.starts_with("activity:") {
        return;
    }
    let write = async {
        if succeeded
            && call.is_read()
            && db::activities::read_sampled(
                command,
                call.caller_ip.as_deref(),
                &call.path,
                call.created_at,
            )
            .await?
        {
            return Ok(());
        }
        let target = route.and_then(|(uri, params)| target(uri, params));
        let mut node = match &target {
            Some((kind, id)) => target_node(kind, id).await?,
            None => None,
        };
        // A target that lives on no node (a database connection) takes the node of a wider one in the path.
        if node.is_none()
            && let Some((_, params)) = route
        {
            for (name, value) in params.iter().rev() {
                if let Some((_, kind)) = TARGET_PARAMS.iter().find(|(p, _)| p == name)
                    && let Some(n) = target_node(kind, value).await?
                {
                    node = Some(n);
                    break;
                }
            }
        }
        let operation_id = (status == StatusCode::ACCEPTED)
            .then(|| body["data"]["id"].as_str().map(str::to_owned))
            .flatten();
        if node.is_none() && operation_id.is_some() {
            node = body["data"]["node"].as_str().map(str::to_owned);
        }
        let error = &body["error"];
        db::activities::insert(&NewActivity {
            request_id: call.request_id.clone(),
            command: command.to_owned(),
            method: call.method.as_str().to_owned(),
            path: call.path.clone(),
            status: if succeeded { "succeeded" } else { "failed" },
            http_status: status.as_u16(),
            error_code: error["code"].as_str().map(str::to_owned),
            message: error["message"].as_str().map(orbit_redact::redact_text),
            caller_ip: call.caller_ip.clone(),
            target_node: node,
            target_type: target.as_ref().map(|(kind, _)| (*kind).to_owned()),
            target_id: target.map(|(_, id)| id),
            operation_id,
            duration_ms: i64::try_from(call.started.elapsed().as_millis()).unwrap_or(i64::MAX),
            properties: json!({
                "method": call.method.as_str(),
                "path": call.path,
                "query": sanitize(&call.query),
                "input": recorded_input(command, &call.input),
            }),
            created_at: call.created_at,
        })
        .await
        .map(|_| ())
    };
    if let Err(err) = write.await {
        tracing::error!(%err, command, "record Activity");
    }
}

#[middleware]
pub async fn record_activity(request: Request, next: Next) -> laravel::http::Response {
    let caller_ip = Some(request.ip().to_string());
    let sent_id = request_id(request.header(REQUEST_ID_HEADER));
    let route = request
        .current_route()
        .map(|r| (r.uri().to_owned(), r.params().to_vec()));
    let mut http = request.into_http();
    let mut call = Call::start(
        caller_ip,
        http.method().clone(),
        http.uri().path().to_owned(),
    );
    call.request_id = sent_id;
    call.query = query_map(http.uri().query());
    let small = http
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|n| n <= LARGEST_RECORDED_BODY);
    if small {
        let body = std::mem::take(http.body_mut());
        let bytes = axum::body::to_bytes(body, LARGEST_RECORDED_BODY as usize)
            .await
            .unwrap_or_default();
        call.input = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        *http.body_mut() = Body::from(bytes);
    }

    let mut response = next.run(Request::from_http(http)).await.into_http();
    if let Ok(value) = HeaderValue::from_str(&call.request_id) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    let Some((uri, params)) = route else {
        return laravel::http::Response::from_http(response);
    };
    let Some(command) = command(&call.method, &uri) else {
        tracing::warn!(%uri, "no command for this route, so no Activity; add its docs page");
        return laravel::http::Response::from_http(response);
    };
    let status = response.status();
    if status.as_u16() < 400 && call.is_read() && command.starts_with("activity:") {
        return laravel::http::Response::from_http(response);
    }

    // The body is read only when the row needs it.
    let mut body = Value::Null;
    if needs_body(status) {
        let (parts, stream) = response.into_parts();
        let bytes = axum::body::to_bytes(stream, usize::MAX)
            .await
            .unwrap_or_default();
        body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        response = axum::http::Response::from_parts(parts, Body::from(bytes));
    }
    record(&call, command, Some((&uri, &params)), status, &body).await;
    laravel::http::Response::from_http(response)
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
            "environment": {"API_KEY": "hunter2"},
            "password": "hunter2",
            "value": "hunter2",
            "command": ["sh", "-c", "curl -H 'Authorization: Bearer abcdefgh12345678' x"],
        });
        let out = sanitize(&input).to_string();
        assert!(!out.contains("hunter2"), "{out}");
        assert!(!out.contains("abcdefgh12345678"), "{out}");
        assert!(out.contains("\"name\":\"web\""));
    }

    #[test]
    fn sql_step_and_schedule_commands_never_reach_a_row() {
        let sql = json!({"sql": "ALTER ROLE app WITH PASSWORD 'x'", "limit": 10});
        assert_eq!(recorded_input("database:query", &sql), Value::Null);
        assert_eq!(
            recorded_input("env:update", &json!({"note": "x"})),
            Value::Null
        );
        let step =
            json!({"name": "auth", "command": "composer config http-basic.repo user s3cret"});
        for command in [
            "instance:setup-step:create",
            "instance:setup-step:update",
            "instance:teardown-step:create",
            "project:dev-deploy-step:update",
            "instance:deploy:step:create",
        ] {
            assert_eq!(
                recorded_input(command, &step),
                json!({"name": "auth"}),
                "{command}"
            );
        }
        let schedule =
            json!({"name": "nightly", "spec": {"command": "s3cret", "calendar": "daily"}});
        assert_eq!(
            recorded_input("project:schedule:create", &schedule),
            json!({"name": "nightly"})
        );
        assert_eq!(
            recorded_input(
                "schedule:create",
                &json!({"name": "n", "command": "s3cret"})
            ),
            json!({"name": "n"})
        );
    }

    #[test]
    fn a_command_without_a_rule_still_drops_command_fields_at_any_depth() {
        let input = json!({
            "name": "web",
            "command": ["sh", "-c", "s3cret"],
            "nested": [{"sql": "s3cret", "script": "s3cret", "keep": 1}],
        });
        let out = recorded_input("something:new", &input);
        assert_eq!(out, json!({"name": "web", "nested": [{"keep": 1}]}));
    }

    #[test]
    fn every_input_rule_names_a_real_command() {
        for (command, _) in INPUT_RULES {
            assert!(
                COMMANDS.iter().any(|(_, _, c)| c == command),
                "{command} is no command; a renamed docs page left its input rule behind"
            );
        }
    }

    fn params(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A route, its parameters and the target they name.
    type Case = (
        &'static str,
        &'static [(&'static str, &'static str)],
        Option<(&'static str, &'static str)>,
    );

    #[test]
    fn the_most_specific_route_parameter_is_the_target() {
        let cases: &[Case] = &[
            (
                "/api/v1/nodes/{node}/firewall-rules/{firewall_rule}",
                &[("node", "n1"), ("firewall_rule", "7")],
                Some(("firewall_rule", "7")),
            ),
            (
                "/api/v1/instances/{instance}/database-connections/{database_connection}",
                &[("instance", "3"), ("database_connection", "shop")],
                Some(("database_connection", "shop")),
            ),
            (
                "/api/v1/instances/{instance}/websocket-apps/{websocket_app}",
                &[("instance", "3"), ("websocket_app", "chat")],
                Some(("websocket_app", "chat")),
            ),
            (
                "/api/v1/instances/{instance}/deploy-steps/{step}",
                &[("instance", "3"), ("step", "build")],
                Some(("instance", "3")),
            ),
            (
                "/api/v1/nodes/{node}/roles/{role}",
                &[("node", "n1"), ("role", "database")],
                Some(("node", "n1")),
            ),
            (
                "/api/v1/nodes/{node}/caddy/sites/{site}",
                &[("node", "n1"), ("site", "a")],
                Some(("node", "n1")),
            ),
            (
                "/api/v1/nodes/{serving_node_id}/access/{consumer_node_id}",
                &[("serving_node_id", "n1"), ("consumer_node_id", "n2")],
                Some(("node", "n1")),
            ),
            (
                "/api/v1/projects/{project}/processes/{process}",
                &[("project", "shop"), ("process", "web")],
                Some(("project", "shop")),
            ),
            (
                "/api/v1/projects/{project}/schedules/{schedule}",
                &[("project", "shop"), ("schedule", "nightly")],
                Some(("project", "shop")),
            ),
            (
                "/api/v1/projects/{project}/setup-steps/{step}",
                &[("project", "shop"), ("step", "migrate")],
                Some(("project", "shop")),
            ),
            ("/api/v1/nodes", &[], None),
        ];
        for (uri, given, want) in cases {
            let got = target(uri, &params(given));
            let want = want.map(|(k, v)| (k, v.to_owned()));
            assert_eq!(got, want, "{uri}");
        }
    }

    #[test]
    fn a_request_id_is_the_callers_uuid_or_a_new_one() {
        let sent = "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81";
        assert_eq!(request_id(Some(sent)), sent);
        assert_ne!(request_id(Some("nope")), "nope");
        assert!(uuid::Uuid::parse_str(&request_id(None)).is_ok());
    }
}

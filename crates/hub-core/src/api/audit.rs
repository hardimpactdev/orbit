//! Shared activity field projection, including the migration scrub.

use axum::http::Method;
use serde_json::{Map, Value, json};

pub const INPUT_FIELDS: &[(&str, &[&str])] = &[
    ("cluster:create", &["name", "tld"]),
    ("cluster:update", &["name", "tld"]),
    ("cluster:node:remove", &["force"]),
    ("cluster:router:unset", &["force"]),
    ("node:add", &["name", "platform"]),
    ("node:update", &["name", "platform"]),
    ("node:action", &["kind"]),
    ("node:firewall-access:set", &["access"]),
    ("node:ufw:retire", &["ufw_rules_sha256"]),
    ("node:role:add", &["role"]),
    ("node:role:remove", &["purge_data"]),
    ("node:pool:expand", &["pool", "size"]),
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
    // Never the command: it may hold a secret.
    ("instance:exec", &["cwd", "timeout_seconds"]),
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
    (
        "conn:environment:register",
        &["environment_id", "label", "url", "is_primary_agent"],
    ),
];

pub const QUERY_FIELDS: &[(&str, &[&str])] = &[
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
    ("schedule:list", &["target_type", "target_id", "limit"]),
    ("schedule:logs", &["lines"]),
];

pub fn input_fields(command: &str) -> &'static [&'static str] {
    // SQL, environment updates, and Conn settings patches keep no input. New commands default to the same rule.
    approved_fields(INPUT_FIELDS, command)
}

pub fn query_fields(command: &str) -> &'static [&'static str] {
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
pub fn properties(command: &str, method: &str, path: &str, query: &Value, input: &Value) -> Value {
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
pub fn error_message(command: &str, method: &str, message: Option<&str>) -> Option<String> {
    if matches!(method, "GET" | "HEAD")
        && super::catalogue()
            .iter()
            .any(|op| op.method == Method::GET && op.name == command)
    {
        message.map(orbit_redact::redact_text)
    } else {
        None
    }
}

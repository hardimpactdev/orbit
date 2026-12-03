//! `GET /api/v1/activities` (route `activity:list`, ActivitiesController::index / ListActivitiesAction):
//!
//! - ListActivitiesRequest's rules with Laravel's messages, as a 422 `validation.failed` envelope (`The request data is
//!   invalid.`): `limit` (integer 1–200, default 25), `request_id` (UUID), `before_id` (integer ≥ 1), `status`
//!   (string, one of running/succeeded/failed), `command` (string, 1–255 characters), `caller_node_id` and
//!   `target_node_id` (integers ≥ 1).
//! - Every given filter as an AND-ed equality (`before_id` as `id <`), order `id` descending, and rows carrying the
//!   current request's own id left out (`excludeRequestId`), as the action does.
//! - The order of checks: peer identity (403), node access with ServingNode::Gateway (403), then validation (422),
//!   as the middleware runs before the controller's FormRequest.
//! - Each row through ActivityData, with the properties sanitizer; `meta {limit, count, request_id}`.
//! - Wrapped in the read audit (crate::read_audit): path `api/v1/activities`, so a caller's filtered reads share one
//!   sample window, as in PHP.
//!
//! A query beyond PHP's `max_input_vars` (1000) or `max_input_nesting_level` (64) is refused with a 422
//! (`details.query`), where PHP drops the excess.

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{
    ActivityRow, Answer, active_peer, activity_data, error, gateway_access, gateway_db, request_id,
    respond,
};

/// One query parameter as Laravel's request input sees it after TrimStrings and ConvertEmptyStringsToNull. A bracketed
/// name (`limit[]=`) makes the value an array.
#[derive(Debug, Clone)]
enum Input {
    Null,
    Text(String),
    Array(usize),
}

/// The query as validation and the audit both see it (crate::read_audit::query_values), or the bound it exceeds.
fn parse_query(query: Option<&str>) -> Result<Map<String, Value>, String> {
    match crate::read_audit::query_values(query)? {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

fn input(map: &Map<String, Value>, key: &str) -> Option<Input> {
    map.get(key).map(|v| match v {
        Value::Null => Input::Null,
        Value::String(s) => Input::Text(s.clone()),
        Value::Array(items) => Input::Array(items.len()),
        Value::Object(items) => Input::Array(items.len()),
        _ => Input::Array(1),
    })
}

/// FILTER_VALIDATE_INT: an optional sign, no leading zeros, within i64.
fn php_int(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let canonical = digits == "0"
        || (digits
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
            && digits.bytes().all(|b| b.is_ascii_digit()));
    if canonical {
        text.trim_start_matches('+').parse().ok()
    } else {
        None
    }
}

/// is_numeric() for a decimal or exponent string.
fn php_numeric(text: &str) -> Option<f64> {
    let t = text.trim_start();
    if t.is_empty() || t.ends_with(char::is_whitespace) && t.trim_end().is_empty() {
        return None;
    }
    t.trim_end().parse::<f64>().ok().filter(|f| f.is_finite())
}

/// `['sometimes', 'integer', 'min:<min>', ('max:<max>')]` with Laravel's messages. With the integer rule present, the
/// size rules compare the number when the value is numeric, else the string length (null: 0; array: its count), and
/// always use the numeric message form.
fn integer_rule(
    field: &str,
    label: &str,
    value: &Input,
    min: i64,
    max: Option<i64>,
    errors: &mut Map<String, Value>,
) {
    let mut messages = Vec::new();
    let text = match value {
        Input::Text(t) => Some(t.as_str()),
        _ => None,
    };
    if text.and_then(php_int).is_none() {
        messages.push(format!("The {label} field must be an integer."));
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a string length or array count, compared with a small bound"
    )]
    let size = match value {
        Input::Text(t) => php_numeric(t).unwrap_or_else(|| t.chars().count() as f64),
        Input::Null => 0.0,
        Input::Array(n) => *n as f64,
    };
    #[expect(clippy::cast_precision_loss, reason = "small validation bounds")]
    if size < min as f64 {
        messages.push(format!("The {label} field must be at least {min}."));
    }
    #[expect(clippy::cast_precision_loss, reason = "small validation bounds")]
    if let Some(max) = max.filter(|max| size > *max as f64) {
        messages.push(format!("The {label} field must not be greater than {max}."));
    }
    if !messages.is_empty() {
        errors.insert(field.to_owned(), json!(messages));
    }
}

/// `['sometimes', 'string', 'min:<min>', 'max:<max>']`: string-form size messages ("characters"); the size of a
/// non-string is its count (array) or 0 (null).
fn string_rule(
    field: &str,
    label: &str,
    value: &Input,
    min: usize,
    max: usize,
    errors: &mut Map<String, Value>,
) {
    let mut messages = Vec::new();
    if !matches!(value, Input::Text(_)) {
        messages.push(format!("The {label} field must be a string."));
    }
    let size = match value {
        Input::Text(t) => t.chars().count(),
        Input::Null => 0,
        Input::Array(n) => *n,
    };
    if size < min {
        messages.push(format!(
            "The {label} field must be at least {min} characters."
        ));
    }
    if size > max {
        messages.push(format!(
            "The {label} field must not be greater than {max} characters."
        ));
    }
    if !messages.is_empty() {
        errors.insert(field.to_owned(), json!(messages));
    }
}

/// `['sometimes', 'string', Rule::in(['running', 'succeeded', 'failed'])]`.
fn status_rule(value: &Input, errors: &mut Map<String, Value>) {
    let mut messages = Vec::new();
    if !matches!(value, Input::Text(_)) {
        messages.push("The status field must be a string.".to_owned());
    }
    if !matches!(value, Input::Text(t) if ["running", "succeeded", "failed"].contains(&t.as_str()))
    {
        messages.push("The selected status is invalid.".to_owned());
    }
    if !messages.is_empty() {
        errors.insert("status".to_owned(), json!(messages));
    }
}

fn is_uuid(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

pub async fn list(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = audited(peer, &request_id, query.as_deref()).await;
    respond(status, &request_id, body)
}

/// The list operation wrapped in the read audit, for the HTTP route.
pub async fn audited(
    peer: SocketAddr,
    request_id: &str,
    query: Option<&str>,
) -> (StatusCode, Value) {
    audited_query(peer, request_id, Ok(query)).await
}

/// The list operation wrapped in the read audit, for a query that is either given or already known to exceed an input
/// bound (the MCP tool builds its query under the same bounds). Both answer through the same checks and audit.
pub async fn audited_query(
    peer: SocketAddr,
    request_id: &str,
    query: Result<Option<&str>, String>,
) -> (StatusCode, Value) {
    let audited_query = query.as_ref().ok().copied().flatten();
    let audit = crate::read_audit::Read::start(
        "activity:list",
        request_id,
        peer,
        "api/v1/activities".to_owned(),
        audited_query,
    );
    let (status, body, code) = match list_inner(peer, query, request_id).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(error = %e, "activity:list failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    audit.finish(status.as_u16(), code).await;
    (status, body)
}

async fn list_inner(
    peer: SocketAddr,
    query: Result<Option<&str>, String>,
    request_id: &str,
) -> laravel::Result<Answer> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok(denied),
    };
    if let Some(denied) = gateway_access(&consumer).await? {
        return Ok(denied);
    }

    let params = match query.and_then(parse_query) {
        Ok(params) => params,
        Err(bound) => {
            // Explicit refusal at PHP's input bounds, where PHP silently drops the excess.
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"query": [bound]}),
            ));
        }
    };
    let mut errors = Map::new();
    if let Some(v) = input(&params, "limit") {
        integer_rule("limit", "limit", &v, 1, Some(200), &mut errors);
    }
    if let Some(v) = input(&params, "request_id")
        && !matches!(&v, Input::Text(t) if is_uuid(t))
    {
        errors.insert(
            "request_id".into(),
            json!(["The request id field must be a valid UUID."]),
        );
    }
    if let Some(v) = input(&params, "before_id") {
        integer_rule("before_id", "before id", &v, 1, None, &mut errors);
    }
    if let Some(v) = input(&params, "status") {
        status_rule(&v, &mut errors);
    }
    if let Some(v) = input(&params, "command") {
        string_rule("command", "command", &v, 1, 255, &mut errors);
    }
    if let Some(v) = input(&params, "caller_node_id") {
        integer_rule("caller_node_id", "caller node id", &v, 1, None, &mut errors);
    }
    if let Some(v) = input(&params, "target_node_id") {
        integer_rule("target_node_id", "target node id", &v, 1, None, &mut errors);
    }
    if !errors.is_empty() {
        return Ok(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }

    select_activities(&params, request_id).await
}

/// PHP has already validated and encoded the filters on the private Activity socket.
pub async fn from_gateway(
    laravel::axum::extract::Query(params): laravel::axum::extract::Query<Map<String, Value>>,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let result = select_activities(&params, &request_id).await;
    crate::activity_http::gateway_response("activity:list", &request_id, result)
}

async fn select_activities(
    params: &Map<String, Value>,
    request_id: &str,
) -> laravel::Result<Answer> {
    let text = |key: &str| match input(params, key) {
        Some(Input::Text(t)) => Some(t),
        _ => None,
    };
    let limit = text("limit").and_then(|t| php_int(&t)).unwrap_or(25);
    // ListActivitiesAction: every given filter is an AND-ed equality, in the action's order.
    enum Bind {
        Text(String),
        Int(i64),
    }
    let mut filters: Vec<(&str, Bind)> = Vec::new();
    if let Some(r) = text("request_id") {
        filters.push(("request_id = ?", Bind::Text(r)));
    }
    if let Some(b) = text("before_id").and_then(|t| php_int(&t)) {
        filters.push(("id < ?", Bind::Int(b)));
    }
    if let Some(st) = text("status") {
        filters.push(("status = ?", Bind::Text(st)));
    }
    if let Some(c) = text("command") {
        filters.push(("command = ?", Bind::Text(c)));
    }
    if let Some(n) = text("caller_node_id").and_then(|t| php_int(&t)) {
        filters.push(("caller_node_id = ?", Bind::Int(n)));
    }
    if let Some(n) = text("target_node_id").and_then(|t| php_int(&t)) {
        filters.push(("target_node_id = ?", Bind::Int(n)));
    }
    let mut sql = String::from(
        "select id, request_id, command, caller_node_id, target_node_id, caller_ip, status, duration_ms, exit_code,
                error_code, subject_type, subject_id, properties, created_at from activity_log where request_id != ?",
    );
    for (clause, _) in &filters {
        sql.push_str(" and ");
        sql.push_str(clause);
    }
    sql.push_str(" order by id desc limit ?");
    let mut q = gateway_db()?
        .query(laravel::db::sqlx::AssertSqlSafe(sql))
        .bind(request_id.to_owned());
    for (_, bind) in filters {
        q = match bind {
            Bind::Text(t) => q.bind(t),
            Bind::Int(i) => q.bind(i),
        };
    }
    let rows = q.bind(limit).select_as::<ActivityRow>().await?;
    let data: Vec<Value> = rows.iter().map(activity_data).collect();
    Ok((
        StatusCode::OK,
        json!({"data": data, "meta": {"limit": limit, "count": data.len(), "request_id": request_id}}),
        None,
    ))
}

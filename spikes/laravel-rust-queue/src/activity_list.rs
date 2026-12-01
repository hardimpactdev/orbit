//! `GET /api/v1/activities` (route `activity:list`, ActivitiesController::index / ListActivitiesAction), for the
//! subset a client needs to find a worker-created Activity and page through results:
//!
//! - `limit` (integer 1–200, default 25), `request_id` (UUID), `before_id` (integer ≥ 1): ListActivitiesRequest's
//!   rules and Laravel's messages, as a 422 `validation.failed` envelope (`The request data is invalid.`).
//! - Order `id` descending, `before_id` as the keyset boundary, and rows carrying the current request's own id left
//!   out (`excludeRequestId`), as the action does.
//! - The order of checks: peer identity (403), node access with ServingNode::Gateway (403), then validation (422),
//!   as the middleware runs before the controller's FormRequest.
//! - Each row through ActivityData, with the properties sanitizer; `meta {limit, count, request_id}`.
//! - Wrapped in the read audit (crate::read_audit): path `api/v1/activities`, so a caller's filtered reads share one
//!   sample window, as in PHP.
//!
//! Not ported: the `status`, `command`, `caller_node_id` and `target_node_id` filters. A request that sends one is
//! refused with a 422 naming it, rather than answered unfiltered. A query beyond PHP's `max_input_vars` (1000) or
//! `max_input_nesting_level` (64) is refused with a 422 (`details.query`), where PHP drops the excess. A query beyond PHP's `max_input_vars` (1000) or
//! `max_input_nesting_level` (64) is refused with a 422 (`details.query`), where PHP drops the excess.

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{ActivityRow, Answer, active_peer, activity_data, error, gateway_access, gateway_db, request_id, respond};

const UNPORTED: &[&str] = &["status", "command", "caller_node_id", "target_node_id"];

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
    let canonical = digits == "0" || (digits.bytes().next().is_some_and(|b| (b'1'..=b'9').contains(&b)) && digits.bytes().all(|b| b.is_ascii_digit()));
    if canonical { text.trim_start_matches('+').parse().ok() } else { None }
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
fn integer_rule(field: &str, label: &str, value: &Input, min: i64, max: Option<i64>, errors: &mut Map<String, Value>) {
    let mut messages = Vec::new();
    let text = match value {
        Input::Text(t) => Some(t.as_str()),
        _ => None,
    };
    if text.and_then(php_int).is_none() {
        messages.push(format!("The {label} field must be an integer."));
    }
    #[expect(clippy::cast_precision_loss, reason = "a string length or array count, compared with a small bound")]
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

fn is_uuid(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| if [8, 13, 18, 23].contains(&i) { *c == b'-' } else { c.is_ascii_hexdigit() })
}

pub async fn list(ConnectInfo(peer): ConnectInfo<SocketAddr>, RawQuery(query): RawQuery, headers: HeaderMap) -> Response {
    let request_id = request_id(&headers);
    let audit = crate::read_audit::Read::start("activity:list", &request_id, peer, "api/v1/activities".to_owned(), query.as_deref());
    let (status, body, code) = match list_inner(peer, query.as_deref(), &request_id).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(error = %e, "activity:list failed");
            error(StatusCode::INTERNAL_SERVER_ERROR, "gateway.unhandled", "The gateway could not complete the request.", json!({}))
        }
    };
    audit.finish(status.as_u16(), code).await;
    respond(status, &request_id, body)
}

async fn list_inner(peer: SocketAddr, query: Option<&str>, request_id: &str) -> laravel::Result<Answer> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok(denied),
    };
    if let Some(denied) = gateway_access(&consumer).await? {
        return Ok(denied);
    }

    let params = match parse_query(query) {
        Ok(params) => params,
        Err(bound) => {
            // Explicit refusal at PHP's input bounds, where PHP silently drops the excess.
            return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", "The request data is invalid.", json!({"query": [bound]})));
        }
    };
    let mut errors = Map::new();
    if let Some(v) = input(&params, "limit") {
        integer_rule("limit", "limit", &v, 1, Some(200), &mut errors);
    }
    if let Some(v) = input(&params, "request_id")
        && !matches!(&v, Input::Text(t) if is_uuid(t))
    {
        errors.insert("request_id".into(), json!(["The request id field must be a valid UUID."]));
    }
    if let Some(v) = input(&params, "before_id") {
        integer_rule("before_id", "before id", &v, 1, None, &mut errors);
    }
    for unported in UNPORTED {
        if params.contains_key(*unported) {
            errors.insert((*unported).to_owned(), json!([format!("The {unported} filter is not supported by this port.")]));
        }
    }
    if !errors.is_empty() {
        return Ok(error(StatusCode::UNPROCESSABLE_ENTITY, "validation.failed", "The request data is invalid.", Value::Object(errors)));
    }

    let text = |key: &str| match input(&params, key) {
        Some(Input::Text(t)) => Some(t),
        _ => None,
    };
    let limit = text("limit").and_then(|t| php_int(&t)).unwrap_or(25);
    let filter_request_id = text("request_id");
    let before_id = text("before_id").and_then(|t| php_int(&t));

    let mut sql = String::from(
        "select id, request_id, command, caller_node_id, target_node_id, caller_ip, status, duration_ms, exit_code,
                error_code, subject_type, subject_id, properties, created_at from activity_log where request_id != ?",
    );
    if filter_request_id.is_some() {
        sql.push_str(" and request_id = ?");
    }
    if before_id.is_some() {
        sql.push_str(" and id < ?");
    }
    sql.push_str(" order by id desc limit ?");
    let mut q = gateway_db()?.query(laravel::db::sqlx::AssertSqlSafe(sql)).bind(request_id.to_owned());
    if let Some(r) = filter_request_id {
        q = q.bind(r);
    }
    if let Some(b) = before_id {
        q = q.bind(b);
    }
    let rows = q.bind(limit).select_as::<ActivityRow>().await?;
    let data: Vec<Value> = rows.iter().map(activity_data).collect();
    Ok((StatusCode::OK, json!({"data": data, "meta": {"limit": limit, "count": data.len(), "request_id": request_id}}), None))
}

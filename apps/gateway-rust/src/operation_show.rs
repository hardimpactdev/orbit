//! `GET /api/v1/operations/{operation}` (route `operation:show`, OperationsController::show), for a client that holds an
//! alert's `operation_id`. It reproduces, in PHP's order:
//!
//! 1. The route's `whereNumber('operation')`: a non-numeric id matches no route, so it is a 404 before any route
//!    middleware (no peer check, no audit row) with `details: []` (NormalizeErrorDetails did not run).
//! 2. RequireActiveWireGuardPeer (403), then binding: Operation::resolveRouteBinding with `publiclyVisible()` (private
//!    Conn kinds are a 404) and `caller_node_name` from the Node named by `input.caller_node_id`.
//! 3. RequireNodeAccess with ServingNode::OperationOwning: the Operation's Node (whatever its status) or, without one,
//!    the single active Gateway; NodeAccessAuthorizer::allows() against it (crate::activity_http::allows_serving). A
//!    caller refused there still reads an Operation it requested (OperationRequester::follows) with an edge to any Node.
//! 4. ShowOperationRequest: `after_sequence` (integer ≥ 0) is validated, then unused.
//! 5. OperationData::summary(): `input` kept to scalars and strings of at most 512 bytes, `steps` from
//!    `state.native_progress.steps`, the last `native_progress.active` entry for the current step's times, the failure
//!    detail, `overdue_since`, `hold_wait_reason`, `ready_at`, and `poll_after_seconds`.
//! 6. The read audit with the bound Operation as its subject (`App\Models\Operation`, its id, its `node_id`).

use std::net::SocketAddr;

use laravel::axum::extract::{ConnectInfo, Path, RawQuery};
use laravel::axum::http::{HeaderMap, StatusCode};
use laravel::axum::response::Response;
use serde_json::{Map, Value, json};

use crate::activity_http::{
    Answer, NodeRow, One, active_peer, allows_serving, error, gateway_db, gateway_nodes_access,
    request_id, respond,
};
use crate::sanitizer::{php_filter, php_value};

const SUBJECT: &str = "App\\Models\\Operation";
const PRIVATE_KINDS: &[&str] = &["conn.launch", "conn.launch_inspect", "conn.launch_dispatch"];
const TERMINAL: &[&str] = &["succeeded", "failed", "cancelled", "interrupted"];

#[derive(laravel::db::FromRow)]
pub(crate) struct OperationRow {
    id: i64,
    kind: String,
    target_type: String,
    target_id: i64,
    node_id: Option<i64>,
    pub(crate) input: String,
    state: Option<String>,
    result: Option<String>,
    status: String,
    sequence: i64,
    current_step: Option<String>,
    failed_step: Option<String>,
    error_code: Option<String>,
    attempts: i64,
    triggered_by: Option<String>,
    cancel_requested_at: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
    created_at: Option<String>,
    caller_node_name: Option<String>,
}

fn atom(stored: Option<&str>) -> Value {
    stored.map_or(Value::Null, |s| {
        json!(format!("{}+00:00", s.replacen(' ', "T", 1)))
    })
}

fn decoded(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null)
}

pub async fn show(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(operation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = audited(peer, &operation, &request_id, Ok(query.as_deref())).await;
    respond(status, &request_id, body)
}

/// The read as the route runs it, for the HTTP route and the MCP tool (crate::mcp). A query already known to exceed an
/// input bound arrives as Err and is refused through the same checks and audit.
pub async fn audited(
    peer: SocketAddr,
    operation: &str,
    request_id: &str,
    query: Result<Option<&str>, String>,
) -> (StatusCode, Value) {
    if operation.is_empty() || !operation.bytes().all(|b| b.is_ascii_digit()) {
        // No route matched: only global middleware ran, so no audit row and the error details stay a list.
        let (status, body, _) = error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!([]),
        );
        return (status, body);
    }
    let audited_query = query.as_ref().ok().copied().flatten();
    let audit = crate::read_audit::Read::start(
        "operation:show",
        request_id,
        peer,
        format!("api/v1/operations/{operation}"),
        audited_query,
    );
    let (answer, target) = match show_inner(peer, operation, query, request_id).await {
        Ok(done) => done,
        Err(e) => {
            tracing::error!(error = %e, "operation:show failed");
            (
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                ),
                None,
            )
        }
    };
    let (status, body, code) = answer;
    audit
        .finish_with_target(status.as_u16(), code, target)
        .await;
    (status, body)
}

type Target = Option<(&'static str, i64, Option<i64>)>;

async fn show_inner(
    peer: SocketAddr,
    operation: &str,
    query: Result<Option<&str>, String>,
    request_id: &str,
) -> laravel::Result<(Answer, Target)> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok((denied, None)),
    };

    let row = gateway_db()?
        .query(
            "select o.id, o.kind, o.target_type, o.target_id, o.node_id, o.input, o.state, o.result, o.status, o.sequence,
                    o.current_step, o.failed_step, o.error_code, o.attempts, o.triggered_by, o.cancel_requested_at,
                    o.started_at, o.finished_at, o.created_at,
                    (select n.name from nodes n where n.id = json_extract(o.input, '$.caller_node_id')) as caller_node_name
             from operations o where o.id = ? and o.kind not in (?, ?, ?) limit 1",
        )
        .bind(operation.to_owned())
        .bind(PRIVATE_KINDS[0])
        .bind(PRIVATE_KINDS[1])
        .bind(PRIVATE_KINDS[2])
        .select_one_as::<OperationRow>()
        .await?;
    let Some(row) = row else {
        return Ok((
            error(
                StatusCode::NOT_FOUND,
                "http.404",
                "Resource not found.",
                json!({}),
            ),
            None,
        ));
    };
    let target: Target = Some((SUBJECT, row.id, row.node_id));

    if let Some(denied) = owning_access(&consumer, row.node_id, &row.requester(), false).await? {
        return Ok((denied, target));
    }

    let query = match query {
        Ok(query) => query,
        Err(bound) => {
            return Ok((
                error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "validation.failed",
                    "The request data is invalid.",
                    json!({"query": [bound]}),
                ),
                target,
            ));
        }
    };
    if let Some(message) = after_sequence_error(query) {
        return Ok((
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"after_sequence": message}),
            ),
            target,
        ));
    }
    Ok((
        (
            StatusCode::OK,
            json!({"data": summary(&row), "meta": {"request_id": request_id}}),
            None,
        ),
        target,
    ))
}

/// What the requester rule reads of an Operation, so the read and the cancel share it.
pub(crate) struct Requester<'a> {
    pub(crate) kind: &'a str,
    pub(crate) target_type: &'a str,
    pub(crate) target_id: i64,
    pub(crate) triggered_by: Option<&'a str>,
    pub(crate) input: &'a str,
    pub(crate) state: Option<&'a str>,
}

impl OperationRow {
    fn requester(&self) -> Requester<'_> {
        Requester {
            kind: &self.kind,
            target_type: &self.target_type,
            target_id: self.target_id,
            triggered_by: self.triggered_by.as_deref(),
            input: &self.input,
            state: self.state.as_deref(),
        }
    }
}

/// RequireNodeAccess with ServingNode::OperationOwning for `operation:show` (`cancel` false) and `operation:cancel`: None when
/// allowed, else the access refusal. The Operation's Node is found whatever its status, else the single active Gateway. A consumer
/// refused there still follows an Operation it requested with an edge to any Node while Conn is enabled (OperationRequester).
pub(crate) async fn owning_access(
    consumer: &NodeRow,
    node_id: Option<i64>,
    requester: &Requester<'_>,
    cancel: bool,
) -> laravel::Result<Option<Answer>> {
    let owner = match node_id {
        Some(node) => {
            gateway_db()?
                .query("select id, name from nodes where id = ? limit 1")
                .bind(node)
                .select_one_as::<NodeRow>()
                .await?
        }
        None => None,
    };
    let denied = match owner {
        Some(serving) => {
            if allows_serving(consumer.id, serving.id).await? {
                return Ok(None);
            }
            error(
                StatusCode::FORBIDDEN,
                "node_access.required",
                "Node access is required.",
                json!({"consumer_node": {"id": consumer.id, "name": consumer.name}, "serving_node": {"id": serving.id, "name": serving.name}}),
            )
        }
        None => match gateway_nodes_access(consumer).await? {
            // The PHP resolver refuses before the requester check unless it found exactly one Gateway.
            Some(denied) if !denied.1["error"]["details"]["serving_node"].is_null() => denied,
            answer => return Ok(answer),
        },
    };
    if !requested_with_access(requester, consumer.id, cancel).await? {
        return Ok(Some(denied));
    }
    if crate::families::conn_tasks::conn_enabled().await? {
        return Ok(None);
    }
    let mut disabled = error(
        StatusCode::CONFLICT,
        "extension.disabled",
        "The conn extension is disabled.",
        json!({}),
    );
    disabled.1["status"] = json!(409);
    Ok(Some(disabled))
}

/// RequireNodeAccess's fallback after a refusal: the Node that requested the Operation reads it with an edge to any Node
/// (NodeAccessAuthorizer::hasAnyAccess). A refused consumer is neither a Gateway node nor the serving host, and has no edge
/// to the Gateway, so what is left of hasAnyAccess is an edge to some Node.
async fn requested_with_access(
    requester: &Requester<'_>,
    consumer: i64,
    cancel: bool,
) -> laravel::Result<bool> {
    if !requested(requester, consumer, cancel).await? {
        return Ok(false);
    }
    Ok(gateway_db()?
        .query("select null as value from node_access where consumer_node_id = ? limit 1")
        .bind(consumer)
        .select_one_as::<One>()
        .await?
        .is_some())
}

/// OperationRequester::follows() and, for a cancel, cancels(): the kinds a requester follows, each with the target type it
/// records, and a removal and a finalize never cancelled. Instance lifecycle admission records its caller as `node:<id>`; a
/// clone's completion is also read by the Node that created the clone.
async fn requested(
    requester: &Requester<'_>,
    consumer: i64,
    cancel: bool,
) -> laravel::Result<bool> {
    let target = match requester.kind {
        "conn.pairing_create" | "conn.session_hold" => "conn_pairing",
        "conn.pairing_revoke" => "conn_pairing_node",
        "conn.gateway_sessions_revoke" | "conn.environment_renew" => "conn_environment",
        "instance.create" | "instance.finalize" | "instance.complete" | "instance.destroy" => {
            "instance"
        }
        _ => return Ok(false),
    };
    if requester.target_type != target
        || (cancel && matches!(requester.kind, "instance.destroy" | "instance.finalize"))
    {
        return Ok(false);
    }
    let node = format!("node:{consumer}");
    let by_node = requester.triggered_by == Some(node.as_str());
    match requester.kind {
        "instance.create" | "instance.finalize" => Ok(by_node),
        "instance.destroy" => Ok(by_node
            && decoded(requester.state)["conn_destroy_caller_node_id"].as_i64() == Some(consumer)),
        "instance.complete" => {
            if by_node {
                return Ok(true);
            }
            Ok(gateway_db()?
                .query("select null as value from operations where kind = 'instance.create' and target_type = 'instance'
                    and target_id = ? and triggered_by = ? limit 1")
                .bind(requester.target_id)
                .bind(node)
                .select_one_as::<One>()
                .await?
                .is_some())
        }
        _ => Ok(decoded(Some(requester.input))["caller_node_id"].as_i64() == Some(consumer)),
    }
}

/// ShowOperationRequest: `['sometimes', 'integer', 'min:0']` with Laravel's messages (numeric form).
fn after_sequence_error(query: Option<&str>) -> Option<Vec<String>> {
    let params = match crate::read_audit::query_values(query) {
        Ok(Value::Object(map)) => map,
        _ => return Some(vec!["The query exceeds PHP's input bounds.".to_owned()]),
    };
    let value = params.get("after_sequence")?;
    let mut messages = Vec::new();
    let text = value.as_str();
    let int = text.and_then(|t| {
        let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
        let canonical = digits == "0"
            || (digits
                .bytes()
                .next()
                .is_some_and(|b| (b'1'..=b'9').contains(&b))
                && digits.bytes().all(|b| b.is_ascii_digit()));
        if canonical {
            t.trim_start_matches('+').parse::<i64>().ok()
        } else {
            None
        }
    });
    if int.is_none() {
        messages.push("The after sequence field must be an integer.".to_owned());
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "a string length or array count, compared with zero"
    )]
    let size = match value {
        Value::String(t) => t
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(t.chars().count() as f64),
        Value::Array(a) => a.len() as f64,
        Value::Object(o) => o.len() as f64,
        _ => 0.0,
    };
    if size < 0.0 {
        messages.push("The after sequence field must be at least 0.".to_owned());
    }
    (!messages.is_empty()).then_some(messages)
}

/// OperationData::summary($operation, $operation->caller_node_name)->toArray().
pub(crate) fn summary(row: &OperationRow) -> Value {
    let input = decoded(Some(row.input.as_str()));
    let state = decoded(row.state.as_deref());
    let result = decoded(row.result.as_deref());
    let caller_node_id = input.get("caller_node_id").filter(|v| v.is_i64()).cloned();
    let terminal = TERMINAL.contains(&row.status.as_str());
    let progress = state.get("native_progress");
    // end($active): the last entry, in insertion order, of a list or an object.
    let current = progress
        .and_then(|p| p.get("active"))
        .and_then(|a| match a {
            Value::Array(items) => items.last().cloned(),
            Value::Object(map) => map.values().next_back().cloned(),
            _ => None,
        });
    let progress_time = |field: &str| match (
        &row.current_step,
        current.as_ref().and_then(|c| c.get(field)),
    ) {
        (Some(_), Some(Value::String(s))) => json!(s),
        _ => Value::Null,
    };
    let steps: Vec<Value> = progress
        .and_then(|p| p.get("steps"))
        // A list, or the engine's object keyed by step name (Engine::progress): PHP's foreach reads both.
        .and_then(|s| match s {
            Value::Array(items) => Some(items.clone()),
            Value::Object(map) => Some(map.values().cloned().collect()),
            _ => None,
        })
        .map(|rows| {
            rows.iter()
                .filter(|r| r.get("name").is_some_and(Value::is_string) && r.get("job").is_some_and(Value::is_string) && r.get("status").is_some_and(Value::is_string))
                .map(|r| json!({"name": r["name"], "job": r["job"], "status": r["status"],
                    "started_at": r.get("started_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
                    "finished_at": r.get("finished_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null)}))
                .collect()
        })
        .unwrap_or_default();
    let failure = state.get("native_failure");
    let error = match failure
        .and_then(|f| f.get("detail"))
        .and_then(Value::as_str)
    {
        Some(detail) => {
            let mut e = Map::new();
            e.insert(
                "code".into(),
                row.error_code.as_ref().map_or(Value::Null, |c| json!(c)),
            );
            e.insert("detail".into(), json!(detail));
            if row.error_code.as_deref() != Some("operation.timed_out") {
                e.insert(
                    "stderr_recorded".into(),
                    json!(
                        failure.and_then(|f| f.get("stderr_recorded")) == Some(&Value::Bool(true))
                    ),
                );
            }
            Value::Object(e)
        }
        None => Value::Null,
    };
    let poll_after_seconds = if terminal {
        Value::Null
    } else {
        // Not started: 2. A started_at that does not parse is also treated as not started (PHP would fail the cast).
        match row.started_at.as_deref().and_then(|s| {
            laravel::time::Timestamp::strptime("%Y-%m-%d %H:%M:%S %z", format!("{s} +0000")).ok()
        }) {
            None => json!(2),
            Some(started) => {
                let elapsed = laravel::time::Timestamp::now().as_second() - started.as_second();
                json!((2 + (elapsed - 10).max(0) / 10).min(15))
            }
        }
    };
    let hold_wait_reason = match (
        row.status.as_str(),
        state.get("hold_nodes"),
        state.get("hold_wait_reason"),
    ) {
        ("waiting", Some(nodes), Some(Value::String(reason))) if !nodes.is_null() => json!(reason),
        _ => Value::Null,
    };
    json!({
        "id": row.id, "kind": row.kind, "target_type": row.target_type, "target_id": row.target_id,
        "input": php_filter(input.clone(), |v| match v {
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
            Value::String(s) => s.len() <= 512,
            _ => false,
        }),
        "status": row.status, "sequence": row.sequence, "current_step": row.current_step, "failed_step": row.failed_step,
        "error_code": row.error_code,
        "result": if result.is_null() { Value::Null } else { php_value(result.clone()) },
        "cancel_requested": row.cancel_requested_at.is_some(), "attempts": row.attempts, "triggered_by": row.triggered_by,
        "caller_node_id": caller_node_id,
        "caller_node_name": if caller_node_id.is_some() { row.caller_node_name.as_ref().map_or(Value::Null, |n| json!(n)) } else { Value::Null },
        "created_at": atom(row.created_at.as_deref()), "started_at": atom(row.started_at.as_deref()),
        "finished_at": atom(row.finished_at.as_deref()),
        "poll_after_seconds": poll_after_seconds, "assistance": Value::Null, "error": error,
        "current_step_started_at": progress_time("started_at"), "current_step_observed_at": progress_time("observed_at"),
        "steps": steps,
        "overdue_since": state.get("overdue_since").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
        "hold_wait_reason": hold_wait_reason,
        "ready_at": result.get("ready_at").filter(|v| v.is_string()).cloned().unwrap_or(Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(kind: &str, target_type: &str, triggered_by: Option<&str>, input: &str) -> OperationRow {
        OperationRow {
            id: 1,
            kind: kind.into(),
            target_type: target_type.into(),
            target_id: 9,
            node_id: Some(5),
            input: input.into(),
            state: None,
            result: None,
            status: "running".into(),
            sequence: 1,
            current_step: None,
            failed_step: None,
            error_code: None,
            attempts: 1,
            triggered_by: triggered_by.map(Into::into),
            cancel_requested_at: None,
            started_at: None,
            finished_at: None,
            created_at: None,
            caller_node_name: None,
        }
    }

    async fn read(row: &OperationRow, consumer: i64) -> laravel::Result<bool> {
        requested_with_access(&row.requester(), consumer, false).await
    }

    async fn cancel(row: &OperationRow, consumer: i64) -> laravel::Result<bool> {
        requested_with_access(&row.requester(), consumer, true).await
    }

    /// OperationRequester::follows() and the any-access edge of RequireNodeAccess, as the PHP access tests pin them.
    #[tokio::test]
    async fn the_requester_reads_with_an_edge_to_any_node() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let db = gateway_db()?;
                db.query("create table node_access (consumer_node_id integer, serving_node_id integer)")
                    .statement()
                    .await?;
                db.query("create table operations (id integer primary key, kind text, target_type text, target_id integer, triggered_by text)")
                    .statement()
                    .await?;
                db.query("insert into node_access values (21, 9)").statement().await?;
                db.query("insert into operations values (2, 'instance.create', 'instance', 9, 'node:21')")
                    .statement()
                    .await?;

                let pairing = row("conn.pairing_create", "conn_pairing", None, r#"{"caller_node_id":21}"#);
                assert!(read(&pairing, 21).await?);
                // Not its requester, or the requester without an edge, or a target type of another kind.
                assert!(!read(&pairing, 22).await?);
                assert!(!read(&row("conn.pairing_create", "conn_pairing", None, r#"{"caller_node_id":23}"#), 23).await?);
                assert!(!read(&row("conn.pairing_create", "instance", None, r#"{"caller_node_id":21}"#), 21).await?);
                assert!(!read(&row("database.create", "database", Some("node:21"), r#"{"caller_node_id":21}"#), 21).await?);

                let create = row("instance.create", "instance", Some("node:21"), "{}");
                assert!(read(&create, 21).await?);
                assert!(!read(&create, 22).await?);

                // A completion is read by the Node that started it and by the Node whose create admitted the clone.
                let complete = row("instance.complete", "instance", Some("node:30"), "{}");
                assert!(read(&complete, 21).await?);
                assert!(!read(&complete, 22).await?);

                // A removal only for the Node that started it through Conn.
                let mut destroy = row("instance.destroy", "instance", Some("node:21"), "{}");
                assert!(!read(&destroy, 21).await?);
                destroy.state = Some(r#"{"conn_destroy_caller_node_id":21}"#.into());
                assert!(read(&destroy, 21).await?);
                // A removal and a finalize are followed and never cancelled by their requester.
                assert!(!cancel(&destroy, 21).await?);
                assert!(!cancel(&row("instance.finalize", "instance", Some("node:21"), "{}"), 21).await?);
                assert!(read(&row("instance.finalize", "instance", Some("node:21"), "{}"), 21).await?);
                assert!(cancel(&create, 21).await?);
                assert!(cancel(&pairing, 21).await?);
                db.query("create table nodes (id integer primary key, name text, status text)").statement().await?;
                db.query("create table node_roles (node_id integer, role text, status text)").statement().await?;
                db.query("create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer)").statement().await?;
                db.query("insert into nodes values (5, 'serving', 'active')").statement().await?;
                let caller = NodeRow { id: 21, name: "device".into() };
                for cancel in [false, true] {
                    let denied = owning_access(&caller, Some(5), &create.requester(), cancel).await?.expect("Conn is disabled");
                    assert_eq!(denied.0, StatusCode::CONFLICT);
                    assert_eq!(denied.1["error"]["code"], "extension.disabled");
                }
                db.query("insert into settings values ('gateway', 0, 'extension.conn.enabled', '1', 0)").statement().await?;
                assert!(owning_access(&caller, Some(5), &create.requester(), false).await?.is_none());
                db.query("delete from settings").statement().await?;
                db.query("insert into node_access values (21, 5)").statement().await?;
                assert!(owning_access(&caller, Some(5), &create.requester(), true).await?.is_none());
                Ok(())
            })
            .await
    }
}

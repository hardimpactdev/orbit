//! Operation routes and public Operation views.
//!
//! Ported from Orbit's `operation_show.rs` (`public_input`, `summary`, `poll_after_seconds` backoff).
//! Left out: Orbit-only columns not present on Omega's `operations` table (`target_type`, `target_id`,
//! `sequence`, `current_step`, `failed_step`, `error_code`, `attempts`, `triggered_by`, `cancel_requested`,
//! `caller_node_id`, `caller_node_name`, `overdue_since`, `hold_wait_reason`, `assistance`, `steps`);
//! Omega exposes live phases under `progress`.

use axum::{
    Json,
    extract::{Path, Query, rejection::QueryRejection},
};
use chrono::{DateTime, Utc};
use laravel::routing::Router;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit};
use crate::db::{self, Operation, OperationFilter, OperationSummary, Status};

/// Minimum seconds a caller waits before reading a running Operation again.
pub const POLL_AFTER_SECS: u64 = 2;
/// Maximum seconds a caller waits before reading a long-running Operation again.
pub const POLL_MAX_SECS: u64 = 15;
/// Maximum byte length of a string value kept in `operation:show`'s compact `input`.
const COMPACT_INPUT_MAX_STR_BYTES: usize = 512;

pub fn routes(route: &mut Router) {
    route.get("/operations", list);
    route.get("/operations/{id}", show);
}

/// Seconds a caller waits before polling a running Operation again (`gw:operation_show.rs:362-375`):
/// `None` once finished, otherwise `2` growing by `1` every `10` seconds after the first `10`, capped at `15`.
pub fn poll_after_seconds(
    status: Status,
    created_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<u64> {
    if status != Status::Running {
        return None;
    }
    let elapsed = (now - created_at).num_seconds();
    let secs = (POLL_AFTER_SECS as i64 + (elapsed - 10).max(0) / 10).min(POLL_MAX_SECS as i64);
    Some(secs as u64)
}

/// Redacts secret patterns from every string in `value` in place.
fn redact_text_values(value: &mut Value) {
    match value {
        Value::String(s) => *s = orbit_redact::redact_text(s),
        Value::Array(items) => items.iter_mut().for_each(redact_text_values),
        Value::Object(map) => map.values_mut().for_each(redact_text_values),
        _ => {}
    }
}

/// The Operation's public input view (`gw:operation_show.rs:281-296`): removes internal execution
/// fields (`spec` and `content_hash` on `process.create`/`process.update` unless
/// `keyed_runtime_digest` is true, `ownership` on `database_server.destroy`, and internal
/// `rust_clone` fields on `instance.clone`) and redacts secret patterns in text values.
pub(crate) fn public_input(op: &Operation) -> Value {
    let mut input = op.input.clone();
    if matches!(op.kind.as_str(), "process.create" | "process.update")
        && let Some(map) = input.as_object_mut()
        && map.remove("keyed_runtime_digest") != Some(Value::Bool(true))
    {
        map.remove("spec");
        map.remove("content_hash");
    }
    if op.kind == "database_server.destroy"
        && let Some(map) = input.as_object_mut()
    {
        map.remove("ownership");
    }
    if op.kind == "instance.clone"
        && let Some(clone) = input.get_mut("rust_clone").and_then(Value::as_object_mut)
    {
        clone.remove("members");
        clone.remove("member_reload_nonce");
    }
    redact_text_values(&mut input);
    input
}

/// Keeps only scalars (`null`, bool, number) and strings up to 512 bytes in an input object
/// (`gw:operation_show.rs:386-390`).
fn compact_input(input: Value) -> Value {
    match input {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| match v {
                    Value::Null | Value::Bool(_) | Value::Number(_) => true,
                    Value::String(s) => s.len() <= COMPACT_INPUT_MAX_STR_BYTES,
                    _ => false,
                })
                .collect(),
        ),
        other => other,
    }
}

/// The Operation as a `202 Accepted` response shows it: full [`public_input`] and
/// [`poll_after_seconds`] (null once finished).
pub fn view(op: Operation) -> Value {
    view_at(op, Utc::now())
}

fn view_at(op: Operation, now: DateTime<Utc>) -> Value {
    let input = public_input(&op);
    let poll = poll_after_seconds(op.status, op.created_at, now);
    let mut v = json!(op);
    v["input"] = input;
    v["poll_after_seconds"] = json!(poll);
    v
}

/// The Operation as `operation:show` shows it (`gw:operation_show.rs:299-405`): compact scalar-only
/// [`public_input`], [`poll_after_seconds`], and `progress` phases.
pub fn summary(op: Operation, progress: Vec<Value>) -> Value {
    summary_at(op, progress, Utc::now())
}

fn summary_at(op: Operation, progress: Vec<Value>, now: DateTime<Utc>) -> Value {
    let input = compact_input(public_input(&op));
    let poll = poll_after_seconds(op.status, op.created_at, now);
    let mut v = json!(op);
    v["input"] = input;
    v["poll_after_seconds"] = json!(poll);
    v["progress"] = json!(progress);
    v
}

/// A list row: the [`OperationSummary`] (no input or result) plus [`poll_after_seconds`].
fn row(op: OperationSummary) -> Value {
    let poll = poll_after_seconds(op.status, op.created_at, Utc::now());
    let mut v = json!(op);
    v["poll_after_seconds"] = json!(poll);
    v
}

#[derive(Deserialize)]
struct ListQuery {
    node: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    list_page(q).await
}

/// operation-list's input schema: the HTTP filters as named arguments.
pub(crate) fn list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "node": {"type": "string", "description": "Filter by node name, or * for a node.converge over several nodes."},
            "kind": {"type": "string", "description": "Filter by Operation kind, such as node.add, node.converge, or websocket.sync."},
            "status": {"type": "string", "enum": ["running", "succeeded", "failed"], "description": "Filter by Operation status."},
            "limit": {"type": "integer", "minimum": 1, "maximum": super::PAGE_MAX, "description": "Rows, 1 to 200 (default 50)."},
            "cursor": {"type": "string", "description": "meta.next_cursor from the previous page."},
        },
        "additionalProperties": false,
    })
}

/// operation-show's input schema: the Operation UUID.
pub(crate) fn show_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string", "format": "uuid", "description": "The Operation UUID from a 202 Accepted reply or operation-list."},
        },
        "required": ["id"],
        "additionalProperties": false,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolListQuery {
    node: Option<String>,
    kind: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// operation-list over MCP: the same checks and answer shape as `GET /api/v1/operations`.
pub(crate) async fn list_tool(arguments: Value) -> ApiResult<Value> {
    if !arguments.is_object() {
        return Err(ApiError::validation(
            "arguments",
            "arguments must be an object",
        ));
    }
    let q: ToolListQuery = serde_json::from_value(arguments)
        .map_err(|e| ApiError::validation("arguments", e.to_string()))?;
    let limit = match q.limit {
        None => None,
        Some(n) => Some(usize::try_from(n).map_err(|_| {
            ApiError::validation(
                "limit",
                format!("limit must be between 1 and {}", super::PAGE_MAX),
            )
        })?),
    };
    let Json(body) = list_page(ListQuery {
        node: q.node,
        kind: q.kind,
        status: q.status,
        limit,
        cursor: q.cursor,
    })
    .await?;
    Ok(body)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolShowArgs {
    id: String,
}

/// operation-show over MCP: the same checks and answer shape as `GET /api/v1/operations/{id}`.
pub(crate) async fn show_tool(arguments: Value) -> ApiResult<Value> {
    if !arguments.is_object() {
        return Err(ApiError::validation(
            "arguments",
            "arguments must be an object",
        ));
    }
    let Some(_) = arguments
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(ApiError::validation("id", "id must be a non-empty string"));
    };
    let args: ToolShowArgs = serde_json::from_value(arguments)
        .map_err(|e| ApiError::validation("arguments", e.to_string()))?;
    record(&args.id).await
}

async fn list_page(q: ListQuery) -> ApiResult {
    let limit = page_limit(q.limit)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(Status::parse(s).ok_or_else(|| {
            ApiError::validation("status", "status must be running, succeeded or failed")
        })?),
    };
    let before = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))?,
        ),
    };
    let filter = OperationFilter {
        node: q.node.as_deref(),
        kind: q.kind.as_deref(),
        status,
        before,
    };
    let mut rows = db::list_operations(&filter, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last()
            .map(|(rowid, _)| encode_cursor(&rowid.to_string()))
    } else {
        None
    };
    let items: Vec<Value> = rows.into_iter().map(|(_, op)| row(op)).collect();
    Ok(page(items, next))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(record(&id).await?))
}

/// The Operation as `operation:show` shows it, with its compact input, backoff, and progress.
async fn record(id: &str) -> ApiResult<Value> {
    let not_found = || ApiError::not_found(format!("operation {id} not found"));
    let uuid: Uuid = id.parse().map_err(|_| not_found())?;
    let op = db::get_operation(uuid).await?.ok_or_else(not_found)?;
    let progress = crate::operations::progress::list(uuid).await?;
    Ok(summary(op, progress))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use chrono::TimeDelta;
    use laravel::Application;

    use super::*;
    use crate::api::tests::{call, state};

    fn sample(kind: &str, input: Value, created_at: DateTime<Utc>, status: Status) -> Operation {
        Operation {
            id: Uuid::new_v4(),
            node: "n1".into(),
            kind: kind.into(),
            input,
            status,
            result: None,
            error: None,
            created_at,
            finished_at: (status != Status::Running).then_some(created_at),
        }
    }

    #[test]
    fn poll_after_seconds_grows_from_2_to_15_and_is_null_when_finished() {
        let start = Utc::now();
        for (elapsed, expected) in [
            (-5, Some(2)),
            (0, Some(2)),
            (10, Some(2)),
            (19, Some(2)),
            (20, Some(3)),
            (30, Some(4)),
            (60, Some(7)),
            (130, Some(14)),
            (140, Some(15)),
            (600, Some(15)),
        ] {
            assert_eq!(
                poll_after_seconds(Status::Running, start, start + TimeDelta::seconds(elapsed)),
                expected,
                "elapsed={elapsed}s"
            );
        }
        assert_eq!(
            poll_after_seconds(Status::Succeeded, start, start + TimeDelta::seconds(30)),
            None
        );
        assert_eq!(
            poll_after_seconds(Status::Failed, start, start + TimeDelta::seconds(30)),
            None
        );
    }

    #[test]
    fn public_input_strips_internal_fields_and_redacts_secret_text() {
        let now = Utc::now();
        let proc_unkeyed = sample(
            "process.create",
            json!({
                "process": 1,
                "spec": {"environment": {"SECRET": "x"}},
                "content_hash": "abc",
                "note": "Bearer secret12345678",
            }),
            now,
            Status::Running,
        );
        assert_eq!(
            public_input(&proc_unkeyed),
            json!({"process": 1, "note": "Bearer [REDACTED]"})
        );

        let proc_keyed = sample(
            "process.update",
            json!({
                "process": 2,
                "keyed_runtime_digest": true,
                "spec": {"name": "web"},
                "content_hash": "digest",
            }),
            now,
            Status::Running,
        );
        assert_eq!(
            public_input(&proc_keyed),
            json!({"process": 2, "spec": {"name": "web"}, "content_hash": "digest"})
        );

        let db_destroy = sample(
            "database_server.destroy",
            json!({"slug": "pg", "ownership": {"secret": "internal"}}),
            now,
            Status::Running,
        );
        assert_eq!(public_input(&db_destroy), json!({"slug": "pg"}));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn operation_show_returns_compact_summary_and_growing_backoff(app: Application) {
        let s = state(&app).await;
        let created_at = Utc::now() - TimeDelta::seconds(65);
        let long_text = "a".repeat(513);
        let max_ok = "b".repeat(512);
        let op = sample(
            "process.create",
            json!({
                "process": 7,
                "start": true,
                "label": max_ok,
                "oversized": long_text,
                "fields": ["command"],
                "nested": {"a": 1},
                "spec": {"command": ["/bin/true"]},
                "content_hash": "deadbeef",
                "optional": null,
            }),
            created_at,
            Status::Running,
        );
        db::insert_operation(&op).await.unwrap();

        let (status, body) = call(
            &s,
            Method::GET,
            &format!("/api/v1/operations/{}", op.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let d = &body["data"];
        assert_eq!(d["poll_after_seconds"], 7);
        assert_eq!(
            d["input"],
            json!({"process": 7, "start": true, "label": max_ok, "optional": null})
        );
        assert!(d["progress"].is_array());

        // List rows also report the growing backoff.
        let (status, list) = call(&s, Method::GET, "/api/v1/operations", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["data"][0]["poll_after_seconds"], 7);

        let mut done = op.clone();
        done.status = Status::Succeeded;
        done.finished_at = Some(Utc::now());
        db::finish_operation(&done).await.unwrap();
        let (status, body) = call(
            &s,
            Method::GET,
            &format!("/api/v1/operations/{}", op.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["poll_after_seconds"], Value::Null);
    }

    fn websocket_serving_app() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                if kind == orbit_proto::action::WEBSOCKET_REGISTRY_APPLY {
                    Ok(json!({
                        "epoch": params["snapshot"]["epoch"],
                        "revision": params["snapshot"]["revision"],
                        "listener": {"bridge_address": null, "certificate": "PEM"},
                    }))
                } else {
                    Ok(json!({}))
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    async fn mcp_call(s: &crate::api::tests::TestState, method: &str, params: Value) -> Value {
        use laravel::testing::MakesHttpRequests;
        let res = s
            .app
            .request(Method::POST, "/mcp")
            .token("t")
            .json(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .await;
        assert!(res.header("x-orbit-request-id").is_some());
        serde_json::from_str(&res.text()).unwrap()
    }

    async fn mcp_tool(
        s: &crate::api::tests::TestState,
        name: &str,
        arguments: Value,
    ) -> (bool, Value) {
        let reply = mcp_call(
            s,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await;
        let result = &reply["result"];
        let body: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        (result["isError"] == true, body)
    }

    #[laravel::test(app = websocket_serving_app)]
    async fn mcp_operation_list_and_show_match_http_and_follow_websocket_sync(app: Application) {
        let s = state(&app).await;

        // 1. tools/list advertises both tools as read-only.
        let tools = mcp_call(&s, "tools/list", json!({})).await["result"]["tools"]
            .as_array()
            .unwrap()
            .clone();
        for name in ["operation-list", "operation-show"] {
            let entry = tools
                .iter()
                .find(|t| t["name"] == name)
                .unwrap_or_else(|| panic!("{name} missing from tools/list"));
            assert_eq!(entry["annotations"]["readOnlyHint"], true);
        }

        // 2. Seed two Operations and compare MCP shapes to HTTP verbatim.
        let now = Utc::now();
        let op_a = sample(
            "node.role_add",
            json!({"role": "database", "secret": "Bearer secret12345678", "nested": {"x": 1}}),
            now - TimeDelta::seconds(35),
            Status::Running,
        );
        let mut op_b = sample(
            "node.action",
            json!({"kind": "ping"}),
            now - TimeDelta::seconds(5),
            Status::Succeeded,
        );
        op_b.node = "n2".into();
        db::insert_operation(&op_a).await.unwrap();
        db::insert_operation(&op_b).await.unwrap();

        let (st, http_show) = call(
            &s,
            Method::GET,
            &format!("/api/v1/operations/{}", op_a.id),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{http_show}");
        let (is_err, mcp_show) = mcp_tool(&s, "operation-show", json!({"id": op_a.id})).await;
        assert!(!is_err, "{mcp_show}");
        assert_eq!(mcp_show, http_show);
        assert_eq!(
            mcp_show["data"]["input"],
            json!({"role": "database", "secret": "Bearer [REDACTED]"})
        );

        let (st, http_list) = call(
            &s,
            Method::GET,
            "/api/v1/operations?limit=1&status=running&node=n1",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{http_list}");
        let (is_err, mcp_list) = mcp_tool(
            &s,
            "operation-list",
            json!({"limit": 1, "status": "running", "node": "n1"}),
        )
        .await;
        assert!(!is_err, "{mcp_list}");
        assert_eq!(mcp_list, http_list);

        // Cursor pagination over MCP matches HTTP.
        let (is_err, page1) = mcp_tool(&s, "operation-list", json!({"limit": 1})).await;
        assert!(!is_err, "{page1}");
        let cursor = page1["meta"]["next_cursor"].as_str().unwrap().to_owned();
        let (is_err, page2) =
            mcp_tool(&s, "operation-list", json!({"limit": 1, "cursor": cursor})).await;
        assert!(!is_err, "{page2}");
        assert_eq!(page2["data"][0]["id"], op_a.id.to_string());
        assert_eq!(page2["meta"]["next_cursor"], Value::Null);

        // 3. Validation and not-found errors match HTTP envelopes with status.
        let (is_err, err_missing) = mcp_tool(&s, "operation-show", json!({})).await;
        assert!(is_err);
        assert_eq!(err_missing["status"], 422);
        assert_eq!(err_missing["error"]["code"], "validation.failed");

        let (is_err, err_missing_op) =
            mcp_tool(&s, "operation-show", json!({"id": "not-a-uuid"})).await;
        assert!(is_err);
        assert_eq!(err_missing_op["status"], 404);
        assert_eq!(err_missing_op["error"]["code"], "not_found");

        let (is_err, err_bad_status) =
            mcp_tool(&s, "operation-list", json!({"status": "bogus"})).await;
        assert!(is_err);
        assert_eq!(err_bad_status["status"], 422);
        assert_eq!(err_bad_status["error"]["code"], "validation.failed");

        let (is_err, err_bad_limit) = mcp_tool(&s, "operation-list", json!({"limit": 0})).await;
        assert!(is_err);
        assert_eq!(err_bad_limit["status"], 422);
        assert_eq!(err_bad_limit["error"]["code"], "validation.failed");

        // 4. Operation-starting MCP tool (`websocket-sync`) can be followed end-to-end over MCP.
        db::insert_node("ws", "10.0.0.7", &["websocket".into()], now)
            .await
            .unwrap();
        db::set_role("ws", "websocket", "active", now)
            .await
            .unwrap();
        let seal_key = s.bus.agent().unwrap().seal_key("ws");
        db::record_seal_key("ws", &seal_key).await.unwrap();
        crate::presence::test_heartbeat("ws", now).await.unwrap();

        let (is_err, started) = mcp_tool(&s, "websocket-sync", json!({})).await;
        assert!(!is_err, "{started}");
        let sync_id = started["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(started["data"]["kind"], "websocket.sync");

        let mut final_show = Value::Null;
        for _ in 0..100 {
            let (is_err, shown) = mcp_tool(&s, "operation-show", json!({"id": &sync_id})).await;
            assert!(!is_err, "{shown}");
            if shown["data"]["status"] != "running" {
                final_show = shown;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(final_show["data"]["status"], "succeeded", "{final_show}");
        assert_eq!(final_show["data"]["poll_after_seconds"], Value::Null);

        let (is_err, synced_list) =
            mcp_tool(&s, "operation-list", json!({"kind": "websocket.sync"})).await;
        assert!(!is_err, "{synced_list}");
        assert_eq!(synced_list["data"][0]["id"], sync_id);

        // 5. MCP tool calls are audited in activities (reads under include_reads, errors always).
        let (st, failed_show) = call(
            &s,
            Method::GET,
            "/api/v1/activities?command=operation:show&status=failed",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{failed_show}");
        assert_eq!(failed_show["data"].as_array().unwrap().len(), 2);

        let (st, ok_show) = call(
            &s,
            Method::GET,
            &format!(
                "/api/v1/activities?include_reads=true&command=operation:show&target_type=operation&target_id={sync_id}"
            ),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{ok_show}");
        assert_eq!(ok_show["data"].as_array().unwrap().len(), 1);
        assert_eq!(ok_show["data"][0]["target_node"], "ws");

        let (st, sync_act) = call(
            &s,
            Method::GET,
            "/api/v1/activities?command=websocket:sync",
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{sync_act}");
        assert_eq!(sync_act["data"][0]["operation_id"], sync_id);
        assert_eq!(sync_act["data"][0]["target_node"], "ws");
    }
}

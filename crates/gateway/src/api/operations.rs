//! Operation routes and public Operation views.
//!
//! Ported from Orbit's `operation_show.rs` (`public_input`, `summary`, `poll_after_seconds` backoff).
//! Left out: Orbit-only columns not present on Omega's `operations` table (`target_type`, `target_id`,
//! `sequence`, `current_step`, `failed_step`, `attempts`, `triggered_by`, `cancel_requested`,
//! `caller_node_id`, `caller_node_name`, `overdue_since`, `hold_wait_reason`, `assistance`, `steps`);
//! Omega exposes live phases under `progress`.

use axum::{
    extract::{Path, Query, rejection::QueryRejection},
    response::Response,
};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::db::{self, Operation, OperationFilter, OperationSummary, Status};

/// Minimum seconds a caller waits before reading a running Operation again.
pub const POLL_AFTER_SECS: u64 = 2;
/// Maximum seconds a caller waits before reading a long-running Operation again.
pub const POLL_MAX_SECS: u64 = 15;
/// Maximum byte length of a string value kept in `operation:show`'s compact `input`.
const COMPACT_INPUT_MAX_STR_BYTES: usize = 512;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("operation:list", "/operations", list);
    route.get("operation:show", "/operations/{id}", show);
    route.post("operation:cancel", "/operations/{operation}/cancel", cancel);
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
    if op.kind == crate::operations::conn::HOLD
        && let Some(map) = input.as_object_mut()
    {
        map.remove("consumer_identity");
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

async fn list_page(q: ListQuery) -> ApiResult {
    let limit = page_limit(q.limit)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(Status::parse(s).ok_or_else(|| {
            ApiError::validation(
                "status",
                "status must be running, succeeded, failed or cancelled",
            )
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

async fn cancel(state: Inject<crate::AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let op = find(&id).await?;
    let finished = || {
        ApiError::conflict(
            "operation.already_finished",
            "The Operation already finished.",
        )
    };
    if op.status != Status::Running {
        return Err(finished());
    }
    if state.operation_runs.request(op.id) {
        return Ok(accepted(op));
    }
    // The runner may have finished between the first read and the signal.
    if find(&id).await?.status != Status::Running {
        return Err(finished());
    }
    Err(ApiError::conflict(
        "operation.cancel_unavailable",
        "The Operation could not be stopped safely.",
    ))
}

/// The Operation as `operation:show` shows it, with its compact input, backoff, and progress.
async fn record(id: &str) -> ApiResult<Value> {
    let op = find(id).await?;
    let progress = crate::operations::progress::list(op.id).await?;
    Ok(summary(op, progress))
}

async fn find(id: &str) -> ApiResult<Operation> {
    let not_found = || ApiError::not_found(format!("operation {id} not found"));
    let uuid: Uuid = id.parse().map_err(|_| not_found())?;
    db::get_operation(uuid).await?.ok_or_else(not_found)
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
            error_code: None,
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

    #[laravel::test(app = crate::app::testing)]
    async fn failed_job_has_a_code_independent_of_its_message(app: Application) {
        let s = state(&app).await;
        let op = crate::operations::start(&s, "n1", "node.action", json!({}), |_| async {
            Err("other.code: failed to run".into())
        })
        .await
        .unwrap();

        let done = crate::api::tests::finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], "operation.failed", "{done}");
        assert_eq!(done["error"], "other.code: failed to run", "{done}");

        let (status, list) = call(&s, Method::GET, "/api/v1/operations", None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list["data"][0]["error_code"], "operation.failed", "{list}");
    }

    fn websocket_serving_app() -> Application {
        crate::app::testing_mcp_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                if kind == orbit_proto::action::WEBSOCKET_LISTENER {
                    Ok(json!({
                        "epoch": params["snapshot"]["epoch"],
                        "revision": params["snapshot"]["revision"],
                        "listener": {"bridge_address": null},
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
        use crate::api::tests::GatewayRequests;
        let res = s
            .app
            .request(Method::POST, "/mcp")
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

    static CANCEL_SIGNAL: tokio::sync::Notify = tokio::sync::Notify::const_new();

    fn cancellation_app() -> Application {
        use orbit_proto::{
            action,
            rpc::{self, Call},
        };

        crate::app::testing_mcp_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
                action::INSTANCE_SETUP => Err(rpc::cancelled()),
                rpc::CancelOrder::KIND => {
                    CANCEL_SIGNAL.notify_one();
                    Ok(json!(rpc::CancelOrderReply::Signaled))
                }
                _ => panic!("unexpected action {kind}"),
            });
            agent.hold_kind(action::INSTANCE_SETUP);
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = cancellation_app)]
    async fn cancellation_returns_before_the_agent_settles_progress_and_releases_locks(
        app: Application,
    ) {
        use std::time::Duration;

        use crate::operations::{self, instances::instance_key, progress};
        use orbit_proto::{
            Progress, action,
            rpc::{Call, CancelOrder},
        };

        let s = state(&app).await;
        let node = "n1";
        let instance = 17;
        let agent = s.bus.agent().unwrap();
        db::insert_node(node, "h", &[], Utc::now()).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        let op = operations::start(
            &s,
            node,
            action::INSTANCE_SETUP,
            json!({"instance_id": instance}),
            |state| async move {
                operations::send_action(&state, node, action::INSTANCE_SETUP, json!({})).await
            },
        )
        .await
        .unwrap();
        agent.wait_for_held_receipt().await;
        let order = agent.runs()[0].order.clone();
        let pending = Progress {
            order: order.clone(),
            phase: "setup".into(),
            state: "running".into(),
            seconds: None,
            detail: None,
        };
        assert!(progress::record(node, &pending).await.unwrap());
        crate::realtime::drain(&s, |_, _| std::future::ready(true)).await;
        let key = instance_key(instance);
        let id = op.id;
        let path = format!("/api/v1/operations/{id}/cancel");
        let wait = Duration::from_secs(5);
        let (status, body) = tokio::time::timeout(wait, call(&s, Method::POST, &path, None))
            .await
            .expect("HTTP returns while the receipt is held");
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["id"], id.to_string());
        assert_eq!(body["data"]["status"], "running");
        assert!(body["data"]["poll_after_seconds"].as_u64().unwrap() > 0);

        let args = json!({"operation": id});
        let (error, body) =
            tokio::time::timeout(wait, mcp_tool(&s, "operation-cancel", args.clone()))
                .await
                .expect("MCP returns while the receipt is held");
        assert!(!error, "{body}");
        assert_eq!(body["operation"]["id"], id.to_string());
        assert_eq!(body["operation"]["status"], "running");
        assert_eq!(body["poll"]["tool"], "operation-show");
        assert_eq!(
            body["poll"]["after_seconds"],
            body["operation"]["poll_after_seconds"]
        );
        assert!(body["poll"]["after_seconds"].as_u64().unwrap() > 0);

        tokio::time::timeout(wait, CANCEL_SIGNAL.notified())
            .await
            .unwrap();
        assert!(s.locks.held(&key));
        assert_eq!(
            db::get_operation(id).await.unwrap().unwrap().status,
            Status::Running
        );
        crate::realtime::drain(&s, |subject, _| {
            assert_ne!(subject, "orbit.events.operation.updated");
            std::future::ready(true)
        })
        .await;

        s.bus.release_held();
        let _claim = s
            .locks
            .claim([key], Some(wait))
            .await
            .expect("cancellation releases the lock");
        let (status, body) = call(&s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["status"], "cancelled");
        assert_eq!(body["data"]["poll_after_seconds"], Value::Null);
        assert_eq!(body["data"]["progress"][0]["state"], "cancelled");
        assert!(!progress::record(node, &pending).await.unwrap());
        let requests = agent.runs();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].kind, CancelOrder::KIND);
        assert_eq!(
            requests[1].params,
            json!({"id": order, "kind": action::INSTANCE_SETUP})
        );

        let (_, activity) = call(
            &s,
            Method::GET,
            "/api/v1/activities?command=operation:cancel",
            None,
        )
        .await;
        assert_eq!(activity["data"][0]["target_type"], "operation");
        assert_eq!(activity["data"][0]["target_id"], id.to_string());
        assert_eq!(activity["data"][0]["operation_id"], id.to_string());
        assert_eq!(activity["data"][0]["status"], "succeeded");
        let (error, refusal) = mcp_tool(&s, "operation-cancel", args).await;
        assert!(error, "{refusal}");
        assert_eq!(refusal["status"], 409);
        assert_eq!(refusal["error"]["code"], "operation.already_finished");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn cancellation_refuses_an_operation_that_finished(app: Application) {
        let s = state(&app).await;
        let mut op = crate::operations::record("n1", "node.action", json!({}))
            .await
            .unwrap();
        op.status = Status::Succeeded;
        op.finished_at = Some(Utc::now());
        db::finish_operation(&op).await.unwrap();

        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/operations/{}/cancel", op.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "operation.already_finished");
        assert_eq!(
            db::get_operation(op.id).await.unwrap().unwrap().status,
            Status::Succeeded
        );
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
        let sync_id = started["operation"]["id"].as_str().unwrap();
        assert_eq!(started["operation"]["kind"], "websocket.sync");
        assert_eq!(
            started["poll"],
            json!({"tool": "operation-show", "after_seconds": 2})
        );
        assert_eq!(started["operation"]["poll_after_seconds"], 2);

        let (is_err, shown) = mcp_tool(&s, "operation-show", json!({"id": sync_id})).await;
        assert!(!is_err, "{shown}");
        assert_eq!(shown["data"]["id"], sync_id);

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

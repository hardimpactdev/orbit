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
    if !status.is_open() {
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
pub fn public_input(op: &Operation) -> Value {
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
                "status must be queued, running, succeeded, failed or cancelled",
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
    if !op.status.is_open() {
        return Err(finished());
    }
    if state.operation_runs.request(op.id) {
        return Ok(accepted(op));
    }
    // The runner may have finished between the first read and the signal.
    if !find(&id).await?.status.is_open() {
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

    #[laravel::test(app = crate::testing::testing)]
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

    #[laravel::test(app = crate::testing::testing)]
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

    #[laravel::test(app = crate::testing::testing)]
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
}

//! Operation routes.

use axum::extract::{Path, Query, rejection::QueryRejection};
use laravel::routing::Router;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit};
use crate::db::{self, Operation, OperationFilter, OperationSummary, Status};

/// Seconds a caller waits before reading a running Operation again.
pub const POLL_AFTER_SECS: u64 = 2;

pub fn routes(route: &mut Router) {
    route.get("/operations", list);
    route.get("/operations/{id}", show);
}

/// The Operation as the API shows it: the record plus `poll_after_seconds` (null once finished). `show` adds `progress`,
/// the phases a whole action reported.
pub fn view(op: Operation) -> Value {
    with_poll(json!(op), op.status)
}

/// A list row: the [`OperationSummary`] (no input or result) plus `poll_after_seconds`.
fn row(op: OperationSummary) -> Value {
    with_poll(json!(op), op.status)
}

fn with_poll(mut v: Value, status: Status) -> Value {
    v["poll_after_seconds"] = json!(status.is_open().then_some(POLL_AFTER_SECS));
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
    let limit = page_limit(q.limit)?;
    let status =
        match q.status.as_deref() {
            None => None,
            Some(s) => Some(Status::parse(s).ok_or_else(|| {
                ApiError::validation(
                    "status must be queued, running, succeeded, failed or cancelled",
                )
            })?),
        };
    let before = match q.cursor.as_deref() {
        None => None,
        Some(c) => Some(
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("invalid cursor"))?,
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

/// The Operation as operation:show shows it, with its progress, also for a record event.
pub(crate) async fn record(id: &str) -> ApiResult<Value> {
    let not_found = || ApiError::not_found(format!("operation {id} not found"));
    let uuid: Uuid = id.parse().map_err(|_| not_found())?;
    let op = db::get_operation(uuid).await?.ok_or_else(not_found)?;
    let mut v = view(op);
    v["progress"] = json!(crate::operations::progress::list(uuid).await?);
    Ok(v)
}

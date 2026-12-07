//! Operation routes.

use axum::{
    Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{self, Operation, OperationFilter, Status},
};

/// Seconds a caller waits before reading a running Operation again.
pub const POLL_AFTER_SECS: u64 = 2;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/operations", get(list))
        .route("/operations/{id}", get(show))
}

/// The Operation as the API shows it: the record plus `poll_after_seconds` (null once finished).
pub fn view(op: Operation) -> Value {
    let poll = (op.status == Status::Running).then_some(POLL_AFTER_SECS);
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

async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let status =
        match q.status.as_deref() {
            None => None,
            Some(s) => Some(Status::parse(s).ok_or_else(|| {
                ApiError::validation("status must be running, succeeded or failed")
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
    let mut rows = db::list_operations(&state.db.lock().unwrap(), &filter, limit + 1)?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last()
            .map(|(rowid, _)| encode_cursor(&rowid.to_string()))
    } else {
        None
    };
    let items: Vec<Value> = rows.into_iter().map(|(_, op)| view(op)).collect();
    Ok(page(items, next))
}

async fn show(State(state): State<AppState>, Path(id): Path<String>) -> ApiResult {
    let not_found = || ApiError::not_found(format!("operation {id} not found"));
    let uuid: Uuid = id.parse().map_err(|_| not_found())?;
    match db::get_operation(&state.db.lock().unwrap(), uuid)? {
        Some(op) => Ok(data(view(op))),
        None => Err(not_found()),
    }
}

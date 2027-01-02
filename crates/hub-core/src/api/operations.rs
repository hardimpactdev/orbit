//! Operation routes and public Operation views.
//!
//! Ported from Orbit's `operation_show.rs` (`public_input`, `summary`, `poll_after_seconds` backoff).
//! Left out: old PHP Orbit columns not present on the `operations` table (`sequence`, `current_step`,
//! `failed_step`, `attempts`, `triggered_by`, `cancel_requested`, `caller_node_id`, `caller_node_name`,
//! `overdue_since`, `hold_wait_reason`, `assistance`, `steps`);
//! Orbit exposes live phases under `progress`.

use axum::{
    Extension,
    extract::{Path, Query, rejection::QueryRejection},
    response::Response,
};
use chrono::{DateTime, Utc};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use orbit_hub_shared_operations::{
    NOT_FOUND, OperationRecord, OperationStatus, ProgressPhase, TaskTarget, operation_show,
};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, defined_answer, encode_cursor,
    finished_place, finished_window, page, page_limit,
};
use crate::access::Caller;
use crate::db::operation_list::{self, Filter, Order, TARGET_KINDS};
use crate::db::{self, Operation, OperationSummary, Status};

/// Minimum seconds a caller waits before reading a running Operation again.
pub const POLL_AFTER_SECS: u64 = 2;
/// Maximum seconds a caller waits before reading a long-running Operation again.
pub const POLL_MAX_SECS: u64 = 15;
/// Maximum byte length of a string value kept in `operation:show`'s compact `input`.
const COMPACT_INPUT_MAX_STR_BYTES: usize = 512;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("operation:list", "/operations", list);
    route.defined(&operation_show::OPERATION, show);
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
    if op.kind == crate::operations::kind::NODE_CONVERGE
        && let Some(map) = input.as_object_mut()
    {
        map.remove("deferred_agent_pin");
    }
    if op.kind == crate::operations::kinds::tools::UPDATE
        && let Some(map) = input.as_object_mut()
    {
        map.remove("deferred_update");
    }
    redact_text_values(&mut input);
    public_roles(&op.kind, &mut input);
    input
}

/// Shows the roles a node Operation's input or result names under their public names. The stored JSON keeps the name
/// each role is recorded under, which a resumed Operation works with.
fn public_roles(kind: &str, value: &mut Value) {
    fn rename(role: &mut Value) {
        if let Some(public) = role.as_str().map(orbit_proto::ownership_name) {
            *role = public.into();
        }
    }
    fn walk(value: &mut Value) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(walk),
            Value::Object(map) => {
                for (key, member) in map.iter_mut() {
                    match (key.as_str(), member) {
                        ("role", role @ Value::String(_)) => rename(role),
                        ("roles", Value::Array(roles)) => roles.iter_mut().for_each(|role| {
                            rename(role);
                            walk(role);
                        }),
                        ("roles", Value::Object(roles)) => {
                            if let Some(outcome) = roles.remove(orbit_proto::LEGACY_HUB_ROLE) {
                                roles.insert(orbit_proto::HUB_ROLE.into(), outcome);
                            }
                            roles.values_mut().for_each(walk);
                        }
                        ("unchanged", Value::Array(items)) => {
                            for item in items {
                                if let Some(role) =
                                    item.as_str().and_then(|item| item.strip_prefix("role:"))
                                {
                                    *item = format!("role:{}", orbit_proto::ownership_name(role))
                                        .into();
                                }
                            }
                        }
                        (_, member) => walk(member),
                    }
                }
            }
            _ => {}
        }
    }
    if kind.starts_with("node.") {
        walk(value);
    }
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
    public_roles(&op.kind, &mut v["result"]);
    v["input"] = input;
    v["poll_after_seconds"] = json!(poll);
    v
}

/// The Operation as a `202 Accepted` of an operation defined in `orbit-hub-shared-operations` shows it: the shared
/// [`OperationRecord`] with full [`public_input`] and no `progress`.
///
/// # Errors
///
/// None today: every stored Operation fits the shared record. The `Result` keeps the caller's signature.
pub fn accepted_record(op: Operation) -> ApiResult<OperationRecord> {
    let input = public_input(&op);
    Ok(operation_record(op, input, None, None, Utc::now()))
}

/// The Operation as `operation:show` shows it (`gw:operation_show.rs:299-405`): the shared [`OperationRecord`] with
/// compact scalar-only [`public_input`], [`poll_after_seconds`], the stored `progress` phases, and the task it is about.
fn summary_at(
    op: Operation,
    progress: Vec<ProgressPhase>,
    target: Option<TaskTarget>,
    now: DateTime<Utc>,
) -> OperationRecord {
    let input = compact_input(public_input(&op));
    operation_record(op, input, Some(progress), target, now)
}

/// The shared wire record of `op` with its public `input` view. `input` and the stored `result` keep whatever JSON
/// value the Operation's kind stores.
fn operation_record(
    mut op: Operation,
    input: Value,
    progress: Option<Vec<ProgressPhase>>,
    target: Option<TaskTarget>,
    now: DateTime<Utc>,
) -> OperationRecord {
    if let Some(result) = &mut op.result {
        public_roles(&op.kind, result);
    }
    OperationRecord {
        poll_after_seconds: poll_after_seconds(op.status, op.created_at, now),
        id: op.id.to_string(),
        node: op.node,
        kind: op.kind,
        input,
        status: match op.status {
            Status::Queued => OperationStatus::Queued,
            Status::Running => OperationStatus::Running,
            Status::Succeeded => OperationStatus::Succeeded,
            Status::Failed => OperationStatus::Failed,
            Status::Cancelled => OperationStatus::Cancelled,
        },
        result: op.result.unwrap_or(Value::Null),
        error: op.error,
        error_code: op.error_code,
        created_at: timestamp(op.created_at),
        finished_at: op.finished_at.map(timestamp),
        progress,
        target,
    }
}

/// A timestamp as the Hub writes it everywhere else (chrono's serde form: RFC 3339, UTC, `Z`).
fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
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
    target_type: Option<String>,
    target_id: Option<String>,
    error_code: Option<String>,
    finished_from: Option<String>,
    finished_before: Option<String>,
    sort: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

impl ListQuery {
    /// The filters that the caller gave, without the node.
    fn filter(&self) -> ApiResult<Filter<'_>> {
        let window = finished_window(
            self.finished_from.as_deref(),
            self.finished_before.as_deref(),
        )?;
        let status = self.status.as_deref().map(|status| {
            Status::parse(status).ok_or_else(|| {
                ApiError::validation(
                    "status",
                    "status must be queued, running, succeeded, failed or cancelled",
                )
            })
        });
        let status = status.transpose()?;
        if window.is_some() && status.is_some_and(Status::is_open) {
            return Err(ApiError::validation(
                "status",
                "status must be succeeded, failed or cancelled with finished_from",
            ));
        }
        let target = match (self.target_type.as_deref(), self.target_id.as_deref()) {
            (None, None) => None,
            (Some(kind), Some(id)) => Some((kind, id)),
            (None, _) => {
                return Err(ApiError::validation(
                    "target_type",
                    "target_type is required with target_id",
                ));
            }
            (_, None) => {
                return Err(ApiError::validation(
                    "target_id",
                    "target_id is required with target_type",
                ));
            }
        };
        if target.is_some_and(|(kind, _)| !TARGET_KINDS.contains(&kind)) {
            return Err(ApiError::validation(
                "target_type",
                format!("target_type must be one of {}", TARGET_KINDS.join(", ")),
            ));
        }
        Ok(Filter {
            nodes: None,
            kind: self.kind.as_deref(),
            status,
            target,
            error_code: self.error_code.as_deref(),
            window,
        })
    }

    /// The order that the caller asked for, from its cursor on. A cursor belongs to one order.
    async fn order(&self, filter: &Filter<'_>) -> ApiResult<Order> {
        let cursor = self.cursor.as_deref();
        let nodes = filter.nodes.as_deref();
        let order = match (self.sort.as_deref(), &filter.window, cursor) {
            (Some("-duration"), _, None) => Some(Order::longest(nodes).await?),
            (Some("-duration"), _, Some(cursor)) => {
                Order::longest_after(&decode_cursor(cursor)?, nodes).await?
            }
            (Some(_), ..) => return Err(ApiError::validation("sort", "sort must be -duration")),
            (None, Some(window), cursor) => Some(Order::Finished(
                cursor
                    .map(|cursor| finished_place(cursor, window))
                    .transpose()?,
            )),
            (None, None, None) => Some(Order::Newest(None)),
            (None, None, Some(cursor)) => {
                Order::newest_after(&decode_cursor(cursor)?, nodes).await?
            }
        };
        order.ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))
    }
}

/// The Operations on the nodes that the caller reaches, and how many of them match.
async fn list(
    state: Inject<crate::AppState>,
    Extension(caller): Extension<Caller>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let mut filter = q.filter()?;
    let reached = crate::access::reached_nodes(&state, &caller).await?;
    filter.nodes = operation_list::nodes(reached.as_deref(), q.node.as_deref()).await?;
    let order = q.order(&filter).await?;
    let mut rows = operation_list::list(&filter, &order, limit + 1).await?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next = rows.last().filter(|_| more);
    let next = next.map(|last| encode_cursor(&order.position(last)));
    name_tasks(&state, &caller, &mut rows).await?;
    let (total, capped) = operation_list::total(&filter).await?;
    let items: Vec<Value> = rows.into_iter().map(|one| row(one.operation)).collect();
    let mut answer = page(items, next);
    answer.0["meta"]["total"] = json!(total);
    answer.0["meta"]["total_capped"] = json!(capped);
    Ok(answer)
}

/// Gives each task that `rows` are about the identifier and title that `caller` may see.
async fn name_tasks(
    state: &crate::AppState,
    caller: &Caller,
    rows: &mut [operation_list::Listed],
) -> ApiResult<()> {
    let (mut targets, mut records) = (Vec::new(), Vec::new());
    for operation in rows.iter_mut().map(|row| &mut row.operation) {
        if operation.target.kind == "task"
            && let Some(id) = operation.target.id.as_i64()
        {
            records.push((id, operation.created_at));
            targets.push(&mut operation.target);
        }
    }
    let tasks = crate::extensions::task_targets(state, caller, &records).await?;
    for (target, task) in targets.into_iter().zip(tasks) {
        target.name = task.name;
        target.title = task.title;
    }
    Ok(())
}

async fn show(
    state: Inject<crate::AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let record = record(&state, &caller, &id).await?;
    Ok(defined_answer(
        &operation_show::OPERATION,
        200,
        data(record).0,
    ))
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

/// The Operation as `operation:show` shows it, with its compact input, backoff, progress, and the task it is about.
async fn record(state: &crate::AppState, caller: &Caller, id: &str) -> ApiResult<OperationRecord> {
    let op = find(id).await?;
    let progress = crate::operations::progress::list(op.id).await?;
    let task = operation_list::task(op.id).await?;
    let task = task.map(|task| (task, op.created_at));
    let target = crate::extensions::task_targets(state, caller, task.as_slice()).await?;
    Ok(summary_at(
        op,
        progress,
        target.into_iter().next(),
        Utc::now(),
    ))
}

async fn find(id: &str) -> ApiResult<Operation> {
    let not_found = || ApiError::refusal(&NOT_FOUND, format!("operation {id} not found"));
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

    /// The stored Operation keeps the name the role is recorded under; its input and result show the public one.
    #[test]
    fn a_node_operation_shows_the_hub_role_under_its_public_name() {
        // The node has the former name too, and keeps it: only a role is shown under another name.
        const FORMER: &str = orbit_proto::LEGACY_HUB_ROLE;
        let input = json!({"roles": [FORMER, "nats"], "role": FORMER, "node": FORMER});
        let mut op = sample("node.converge", input, Utc::now(), Status::Succeeded);
        op.result = Some(json!({"nodes": {FORMER: {
            "roles": {FORMER: {"status": "converged"}},
            "unchanged": [format!("role:{FORMER}"), format!("tool:apt/{FORMER}")],
        }}}));
        let shown = view(op.clone());
        assert_eq!(
            shown["input"],
            json!({"roles": ["hub", "nats"], "role": "hub", "node": FORMER})
        );
        assert_eq!(
            shown["result"],
            json!({"nodes": {FORMER: {
                "roles": {"hub": {"status": "converged"}},
                "unchanged": ["role:hub", format!("tool:apt/{FORMER}")],
            }}})
        );
        let record = accepted_record(op).unwrap();
        assert_eq!(record.result, shown["result"]);
        assert_eq!(record.input, shown["input"]);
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

    /// The shared record keeps the Hub's timestamp form and public, redacted input, and answers the body every other
    /// `202 Accepted` answers ([`view`]) for any stored input and result, an array result included.
    #[test]
    fn the_shared_record_answers_the_accepted_view_for_every_stored_shape() {
        let now = Utc::now();
        let mut op = sample(
            crate::operations::conn::HOLD,
            json!({"held_id": 1, "consumer": "phone", "consumer_identity": "Bearer secret12345678"}),
            now,
            Status::Succeeded,
        );
        op.result = Some(json!({"instance_id": 1}));
        let record = accepted_record(op.clone()).unwrap();
        assert_eq!(json!(record.created_at), json!(op.created_at));
        assert_eq!(json!(record.finished_at), json!(op.finished_at));
        assert_eq!(record.input, json!({"held_id": 1, "consumer": "phone"}));
        assert_eq!(record.poll_after_seconds, None);
        assert_eq!(record.progress, None);
        assert_eq!(json!(record), view(op.clone()));

        for (input, result) in [
            (
                json!({"kind": "instance.destroy"}),
                Some(json!([{"name": "drain", "seconds": 0.5}])),
            ),
            (json!("Bearer secret12345678"), Some(json!("ok"))),
            (json!({}), None),
        ] {
            op.input = input;
            op.result = result;
            let record = json!(accepted_record(op.clone()).unwrap());
            assert_eq!(record, view(op.clone()));
            assert!(!record.to_string().contains("secret12345678"), "{record}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn operation_show_returns_compact_summary_and_growing_backoff(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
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

    /// The body `operation:show` answered before the shared contract: the stored Operation with its compact public
    /// input, backoff and stored phases.
    fn previous_show(op: &Operation, progress: Value) -> Value {
        let mut v = json!(op);
        v["input"] = compact_input(public_input(op));
        v["poll_after_seconds"] = json!(poll_after_seconds(op.status, op.created_at, Utc::now()));
        v["progress"] = progress;
        v
    }

    /// Every Operation the Hub stored answers the body it answered before the shared contract, through the shared
    /// type: an object, an array (a teardown report) or a scalar input or result, and a phase state the contract does not
    /// list, keep their stored value, still redacted.
    #[laravel::test(app = crate::testing::testing)]
    async fn operation_show_answers_every_stored_shape_as_before(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let show = async |op: &Operation| {
            let (status, body) = call(
                &s,
                Method::GET,
                &format!("/api/v1/operations/{}", op.id),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["data"].clone()
        };

        let mut fits = sample(
            "instance.deploy",
            json!({"instance_id": 1, "note": "Bearer secret12345678"}),
            Utc::now(),
            Status::Running,
        );
        db::insert_operation(&fits).await.unwrap();
        let order = format!("{}.0", fits.id);
        for (phase, state) in [("checkout", "done"), ("steps", "paused")] {
            let report = orbit_proto::Progress {
                order: order.clone(),
                phase: phase.into(),
                state: state.into(),
                seconds: None,
                detail: None,
            };
            assert!(
                crate::operations::progress::record("n1", &report)
                    .await
                    .unwrap(),
                "a new sender's {state} phase is kept"
            );
        }
        let phases = json!([
            {"phase": "checkout", "state": "done", "seconds": null},
            {"phase": "steps", "state": "paused", "seconds": null},
        ]);
        let shown = show(&fits).await;
        assert_eq!(shown, previous_show(&fits, phases.clone()));
        assert_eq!(shown["input"]["note"], "Bearer [REDACTED]");

        fits.status = Status::Succeeded;
        fits.finished_at = Some(Utc::now());
        fits.result = Some(json!({"release": 3}));
        db::finish_operation(&fits).await.unwrap();
        assert_eq!(show(&fits).await, previous_show(&fits, phases));

        let mut teardown = sample(
            "node.action",
            json!({"kind": "instance.destroy"}),
            Utc::now(),
            Status::Running,
        );
        db::insert_operation(&teardown).await.unwrap();
        teardown.status = Status::Succeeded;
        teardown.finished_at = Some(Utc::now());
        teardown.result = Some(json!([{"name": "drain", "seconds": 0.5}]));
        db::finish_operation(&teardown).await.unwrap();
        assert_eq!(show(&teardown).await, previous_show(&teardown, json!([])));

        let scalar = sample(
            "node.action",
            json!("Bearer secret12345678"),
            Utc::now(),
            Status::Running,
        );
        db::insert_operation(&scalar).await.unwrap();
        let shown = show(&scalar).await;
        assert_eq!(shown, previous_show(&scalar, json!([])));
        assert_eq!(shown["input"], "Bearer [REDACTED]");
    }

    /// `contracts/hub-shared-operations/tests/operation-show-node-action.json`: `operation:show` answers of `node.action`
    /// Operations whose stored input or result is not an object, read by the contract crate, Conn and the TypeScript
    /// bridge.
    const NODE_ACTION_ANSWERS: &str = include_str!(
        "../../../../contracts/hub-shared-operations/tests/operation-show-node-action.json"
    );

    /// The Hub answers each shared `node.action` fixture byte for byte from a stored Operation (an array teardown
    /// report, a scalar input, a phase state the contract does not list), and the shared definition reads it.
    #[laravel::test(app = crate::testing::testing)]
    async fn operation_show_answers_the_shared_node_action_fixtures(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let fixtures: Value = serde_json::from_str(NODE_ACTION_ANSWERS).unwrap();
        let stored_inputs = [
            ("teardown", json!({"kind": "instance.destroy"})),
            ("scalar_input", json!("Bearer secret12345678")),
        ];
        for (case, stored_input) in stored_inputs {
            let expected = &fixtures[case]["answer"];
            let shown = &expected["data"];
            let at = |field: &str| {
                shown[field]
                    .as_str()
                    .unwrap()
                    .parse::<DateTime<Utc>>()
                    .unwrap()
            };
            let mut op = sample(
                "node.action",
                stored_input,
                at("created_at"),
                Status::Running,
            );
            op.id = shown["id"].as_str().unwrap().parse().unwrap();
            db::insert_operation(&op).await.unwrap();
            for phase in shown["progress"].as_array().unwrap() {
                let report = orbit_proto::Progress {
                    order: format!("{}.0", op.id),
                    phase: phase["phase"].as_str().unwrap().into(),
                    state: phase["state"].as_str().unwrap().into(),
                    seconds: None,
                    detail: None,
                };
                assert!(
                    crate::operations::progress::record("n1", &report)
                        .await
                        .unwrap(),
                    "{case}"
                );
            }
            op.status = Status::Succeeded;
            op.finished_at = Some(at("finished_at"));
            op.result = Some(shown["result"].clone());
            db::finish_operation(&op).await.unwrap();

            let (status, body) = call(
                &s,
                Method::GET,
                &format!("/api/v1/operations/{}", op.id),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            assert_eq!(&body, expected, "{case}: the shared fixture");
            let bytes = serde_json::to_vec(&body).unwrap();
            let Ok(orbit_hub_shared_operations::Reply::Answer(read)) =
                operation_show::decode(200, &bytes)
            else {
                panic!("{case}: the shared definition reads the answer");
            };
            assert_eq!(
                (&read.input, &read.result),
                (&shown["input"], &shown["result"]),
                "{case}"
            );
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn failed_job_has_a_code_independent_of_its_message(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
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
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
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

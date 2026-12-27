//! `task.history`: one bounded page of a task thread's history, read from its Conn Server's
//! `/export` and `/children` routes with the observer session (`docs/orbit-sidecar.md`, section 4).
//!
//! Conn may send up to 1 MiB of entries per page, and a single entry can be larger still. One
//! answer on the message bus holds little more than that, so the node budgets the JSON-encoded answer to
//! [`TASK_HISTORY_MAX_REPLY_BYTES`]: when a page does not fit, it asks Conn again for just the
//! entries that do. An entry too large to fit by itself is left out and named, and the cursor
//! moves past it. Every page is decoded into the typed mirror in `orbit_proto::conn` and checked
//! before any of it is sent on.

use std::collections::HashSet;
use std::time::Duration;

use orbit_proto::conn::{
    DelegatedFrom, HistoryChildrenPage, HistoryExportPage, HistoryItem, TASK_HISTORY_VERSION,
};
use orbit_proto::rpc::{
    Answer, TASK_HISTORY_MAX_REPLY_BYTES, TaskHistory, TaskHistoryReply, TaskHistoryStatus,
};
use reqwest::{Client, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::Session;

/// One `task.history` call, session included, ends within this.
pub(super) const DEADLINE: Duration = Duration::from_secs(25);
/// The largest Conn page body the node reads: 1 MiB of entries, or one larger entry by itself.
const MAX_PAGE_BODY: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY: usize = 4 * 1024;
/// Conn requests per part at most: the first page, and smaller ones until a page fits.
const ATTEMPTS: usize = 4;
/// The share of the answer a children page may use when the call also reads the export.
const CHILDREN_BUDGET: usize = 128 * 1024;
/// Conn Server's `CURSOR_MAX_LENGTH`.
const MAX_CURSOR: usize = 4_096;

/// The reason of an answer that leaves out entries larger than the budget.
pub const OVERSIZED: &str = "item_too_large: an exported entry exceeds the reply budget by itself; it was left out and its ID is in oversized_items";

const UNAVAILABLE: &str = "conn.unavailable: Conn did not answer the task history request";
const UNSTABLE: &str =
    "conn.history_unstable: Conn's pages kept changing while the node fit them to the reply budget";
const STALLED: &str =
    "conn.cursor_stalled: Conn returned the cursor it was given, so the page did not move";

/// A checked [`TaskHistory`] call: `Some(cursor)` for each part it reads.
pub(super) struct Plan {
    thread: String,
    export: Option<Option<String>>,
    children: Option<Option<String>>,
    limit: u32,
}

impl Plan {
    pub(super) fn new(call: TaskHistory) -> Result<Self, String> {
        if !super::file_id(&call.thread_id) {
            return Err("conn.invalid_thread: the thread ID is invalid".into());
        }
        if !call.include_export && !call.include_children {
            return Err(
                "validation.failed: a task.history call reads the export, the children or both"
                    .into(),
            );
        }
        let part = |included: bool, cursor: Option<String>, name: &str| match (included, cursor) {
            (false, None) => Ok(None),
            (false, Some(_)) => Err(format!(
                "validation.failed: the call names a {name} cursor but does not read the {name}"
            )),
            (true, Some(cursor)) if !cursor_ok(&cursor) => Err(format!(
                "conn.invalid_cursor: the {name} cursor is malformed"
            )),
            (true, cursor) => Ok(Some(cursor)),
        };
        Ok(Self {
            limit: call.page_limit(),
            export: part(call.include_export, call.export_cursor, "export")?,
            children: part(call.include_children, call.children_cursor, "children")?,
            thread: call.thread_id,
        })
    }
}

/// Reads the parts `plan` names: the children first, within [`CHILDREN_BUDGET`] when the export
/// is read too, then the export within what is left of the reply budget.
pub(super) async fn read(
    session: &Session,
    http: &Client,
    plan: Plan,
) -> Result<TaskHistoryReply, String> {
    let mut reply = TaskHistoryReply {
        version: TASK_HISTORY_VERSION,
        thread_id: plan.thread.clone(),
        delegated_from: None,
        status: TaskHistoryStatus::Complete,
        reason: None,
        items: Vec::new(),
        omitted_items: 0,
        oversized_items: Vec::new(),
        export_next_cursor: None,
        export_has_more: false,
        children: Vec::new(),
        children_next_cursor: None,
        children_has_more: false,
    };
    if let Some(cursor) = &plan.children {
        let budget = if plan.export.is_some() {
            CHILDREN_BUDGET
        } else {
            TASK_HISTORY_MAX_REPLY_BYTES
        };
        children(session, http, &plan, cursor.as_deref(), budget, &mut reply).await?;
    }
    if let Some(cursor) = &plan.export {
        export(session, http, &plan, cursor.as_deref(), &mut reply).await?;
    }
    if answer_len(&reply) > TASK_HISTORY_MAX_REPLY_BYTES {
        return Err(
            "conn.history_too_large: the task history page exceeds the reply budget".into(),
        );
    }
    Ok(reply)
}

async fn export(
    session: &Session,
    http: &Client,
    plan: &Plan,
    cursor: Option<&str>,
    reply: &mut TaskHistoryReply,
) -> Result<(), String> {
    let mut limit = plan.limit;
    for _ in 0..ATTEMPTS {
        let page: HistoryExportPage =
            match page(session, http, "export", &plan.thread, cursor, limit).await {
                Ok(page) => page,
                Err(Fetch::TooLarge) if limit > 1 => {
                    limit = 1;
                    continue;
                }
                Err(Fetch::TooLarge) => {
                    return Err(
                    "conn.history_item_too_large: an exported entry is larger than the node reads"
                        .into(),
                );
                }
                Err(Fetch::Failed(error)) => return Err(error),
            };
        check_export(&page, &plan.thread, cursor, limit)?;
        let HistoryExportPage {
            delegated_from,
            items,
            omitted_items,
            next_cursor,
            has_more,
            ..
        } = page;
        reply.delegated_from = delegated_from;
        reply.omitted_items = omitted_items;
        reply.export_next_cursor = next_cursor;
        reply.export_has_more = has_more;
        let fit = fitting(answer_len(reply), &items, TASK_HISTORY_MAX_REPLY_BYTES);
        if fit == items.len() {
            reply.items = items;
            return Ok(());
        }
        if let [alone] = &items[..] {
            let without_children = TaskHistoryReply {
                children: Vec::new(),
                children_next_cursor: None,
                ..reply.clone()
            };
            let base = answer_len(&without_children);
            if fitting(
                base,
                std::slice::from_ref(alone),
                TASK_HISTORY_MAX_REPLY_BYTES,
            ) == 1
            {
                // It fits an answer without the children: leave the export where it was, so
                // the next call, which reads no children, takes the entry.
                reply.omitted_items = 0;
                reply.export_next_cursor = cursor.map(str::to_owned);
                reply.export_has_more = true;
                return Ok(());
            }
            // The entry does not fit by itself: name it and move past it.
            reply.oversized_items.push(alone.item_id.clone());
            reply.status = TaskHistoryStatus::Incomplete;
            reply.reason = Some(OVERSIZED.into());
            return Ok(());
        }
        // The same cursor with a smaller limit gives the same first entries.
        limit = u32::try_from(fit.max(1)).unwrap_or(1);
    }
    Err(UNSTABLE.into())
}

async fn children(
    session: &Session,
    http: &Client,
    plan: &Plan,
    cursor: Option<&str>,
    budget: usize,
    reply: &mut TaskHistoryReply,
) -> Result<(), String> {
    let mut limit = plan.limit;
    for _ in 0..ATTEMPTS {
        let page: HistoryChildrenPage =
            match page(session, http, "children", &plan.thread, cursor, limit).await {
                Ok(page) => page,
                Err(Fetch::TooLarge) if limit > 1 => {
                    limit = 1;
                    continue;
                }
                Err(Fetch::TooLarge) => return Err(invalid("a child row is too large")),
                Err(Fetch::Failed(error)) => return Err(error),
            };
        check_children(&page, &plan.thread, cursor, limit)?;
        reply.children_next_cursor = page.next_cursor;
        reply.children_has_more = page.has_more;
        let fit = fitting(answer_len(reply), &page.children, budget);
        if fit == page.children.len() {
            reply.children = page.children;
            return Ok(());
        }
        if fit == 0 && page.children.len() <= 1 {
            return Err(invalid("a child row is too large"));
        }
        limit = u32::try_from(fit.max(1)).unwrap_or(1);
    }
    Err(UNSTABLE.into())
}

/// How many of `entries`, from the first, fit in `budget` beside an answer of `base` bytes.
fn fitting<T: Serialize>(base: usize, entries: &[T], budget: usize) -> usize {
    let mut used = base;
    for (taken, entry) in entries.iter().enumerate() {
        // The entry and the comma before it.
        used = used.saturating_add(serde_json::to_vec(entry).map_or(usize::MAX, |e| e.len() + 1));
        if used > budget {
            return taken;
        }
    }
    entries.len()
}

/// The length of the answer the node sends, as `orbit_proto::rpc` encodes it.
fn answer_len(reply: &TaskHistoryReply) -> usize {
    serde_json::to_vec(&Answer::Ok(reply)).map_or(usize::MAX, |answer| answer.len())
}

enum Fetch {
    /// The body is larger than [`MAX_PAGE_BODY`].
    TooLarge,
    Failed(String),
}

/// One page of `route`, decoded after its version is checked.
async fn page<T: DeserializeOwned>(
    session: &Session,
    http: &Client,
    route: &str,
    thread: &str,
    cursor: Option<&str>,
    limit: u32,
) -> Result<T, Fetch> {
    let mut query = vec![("limit", limit.to_string())];
    if let Some(cursor) = cursor {
        query.push(("cursor", cursor.to_owned()));
    }
    let response = session
        .orbit_get(http, &format!("threads/{thread}/{route}"))
        .query(&query)
        .send()
        .await
        .map_err(|_| Fetch::Failed(UNAVAILABLE.into()))?;
    if response.status() != StatusCode::OK {
        return Err(Fetch::Failed(refusal(response).await));
    }
    let body = orbit_http::read_bounded_bytes(response, MAX_PAGE_BODY)
        .await
        .map_err(|error| match error {
            orbit_http::BodyError::TooLarge { .. } => Fetch::TooLarge,
            _ => Fetch::Failed(UNAVAILABLE.into()),
        })?;
    #[derive(serde::Deserialize)]
    struct Version {
        version: Option<u64>,
    }
    let version = serde_json::from_slice::<Version>(&body)
        .map_err(|_| Fetch::Failed(invalid("the page is not a JSON object")))?
        .version;
    if version != Some(u64::from(TASK_HISTORY_VERSION)) {
        let sent = version.map_or_else(|| "no version".to_owned(), |v| format!("version {v}"));
        return Err(Fetch::Failed(format!(
            "conn.history_version: Conn sent task history {sent}; this node reads version {TASK_HISTORY_VERSION}"
        )));
    }
    serde_json::from_slice(&body).map_err(|_| {
        Fetch::Failed(invalid(
            "a field or value is not in the task history allowlist",
        ))
    })
}

/// The task error for Conn's refusal. Only the status and a known `reason` are read; the body
/// is never passed on or logged.
async fn refusal(response: Response) -> String {
    #[derive(serde::Deserialize)]
    struct Refusal {
        reason: Option<String>,
    }
    let status = response.status();
    let reason = orbit_http::read_bounded_json::<Refusal>(response, MAX_ERROR_BODY)
        .await
        .ok()
        .and_then(|refusal| refusal.reason);
    let code = status.as_u16();
    match (status, reason.as_deref()) {
        (StatusCode::BAD_REQUEST, Some("invalid_limit")) => {
            "conn.invalid_limit: Conn refused the page limit (HTTP 400 invalid_limit)".into()
        }
        (StatusCode::BAD_REQUEST, Some("invalid_cursor")) => {
            "conn.invalid_cursor: Conn refused the cursor: it is malformed, or belongs to another thread or route (HTTP 400 invalid_cursor)".into()
        }
        (StatusCode::FORBIDDEN, Some("observer_required")) => {
            "conn.observer_required: Conn reads the task history only with the observer session (HTTP 403 observer_required)".into()
        }
        (StatusCode::NOT_FOUND, Some("thread_not_found")) => {
            "conn.thread_not_found: Conn has no such thread, or it was deleted (HTTP 404 thread_not_found)".into()
        }
        (StatusCode::NOT_FOUND, _) => {
            "conn.history_unsupported: Conn does not serve the task history export (HTTP 404)".into()
        }
        (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => {
            format!("conn.unauthorized: Conn refused the node's observer session (HTTP {code})")
        }
        (_, Some(reason @ ("orbit_export_failed" | "orbit_children_failed" | "invalid_query"))) => {
            format!("conn.request_failed: Conn returned HTTP {code} {reason}")
        }
        _ => format!("conn.request_failed: Conn returned HTTP {code}"),
    }
}

fn invalid(detail: &str) -> String {
    format!("conn.response_invalid: Conn sent an invalid task history page: {detail}")
}

/// A Conn cursor: opaque URL-safe text of at most [`MAX_CURSOR`] bytes.
fn cursor_ok(cursor: &str) -> bool {
    (1..=MAX_CURSOR).contains(&cursor.len()) && cursor.bytes().all(|b| b.is_ascii_graphic())
}

/// `hasMore` holds exactly when there is a next cursor, and the next cursor moved.
fn check_cursor(next: Option<&str>, more: bool, given: Option<&str>) -> Result<(), String> {
    match (more, next) {
        (false, None) => Ok(()),
        (true, Some(next)) if cursor_ok(next) => {
            if Some(next) == given {
                Err(STALLED.into())
            } else {
                Ok(())
            }
        }
        _ => Err(invalid("hasMore does not match nextCursor")),
    }
}

fn check_export(
    page: &HistoryExportPage,
    thread: &str,
    cursor: Option<&str>,
    limit: u32,
) -> Result<(), String> {
    if page.thread_id != thread {
        return Err(invalid("it names another thread"));
    }
    if page.items.len() > limit as usize {
        return Err(invalid("it holds more entries than the limit"));
    }
    let mut seen = HashSet::new();
    for item in &page.items {
        if !entry_ok(item) {
            return Err(invalid("an entry does not have its type's fields"));
        }
        if !seen.insert(item.item_id.as_str()) {
            return Err(invalid("an entry appears twice"));
        }
    }
    if page.delegated_from.as_ref().is_some_and(|from| {
        !super::wire_id(&from.environment_id) || !super::wire_id(&from.thread_id)
    }) {
        return Err(invalid("delegatedFrom is malformed"));
    }
    check_cursor(page.next_cursor.as_deref(), page.has_more, cursor)
}

fn entry_ok(item: &HistoryItem) -> bool {
    item.well_formed()
        && super::wire_id(&item.item_id)
        && item.run_id.as_deref().is_none_or(super::wire_id)
}

fn check_children(
    page: &HistoryChildrenPage,
    thread: &str,
    cursor: Option<&str>,
    limit: u32,
) -> Result<(), String> {
    if page.thread_id != thread {
        return Err(invalid("it names another thread"));
    }
    if !super::wire_id(&page.environment_id) {
        return Err(invalid("the environment ID is malformed"));
    }
    if page.children.len() > limit as usize {
        return Err(invalid("it holds more children than the limit"));
    }
    let parent = DelegatedFrom {
        environment_id: page.environment_id.clone(),
        thread_id: thread.to_owned(),
    };
    let mut previous: Option<&str> = None;
    for child in &page.children {
        // A child is exported with its own `task.history` call, so its ID must be one.
        if !super::file_id(&child.thread_id) || child.thread_id == thread {
            return Err(invalid("a child thread ID is malformed"));
        }
        if child.delegated_from.as_ref() != Some(&parent) {
            return Err(invalid("a child was not delegated by this thread"));
        }
        if previous.is_some_and(|previous| previous >= child.thread_id.as_str()) {
            return Err(invalid("the children are not in thread ID order"));
        }
        previous = Some(&child.thread_id);
    }
    check_cursor(page.next_cursor.as_deref(), page.has_more, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> TaskHistory {
        serde_json::from_value(serde_json::json!({"instance_id": 7, "thread_id": "t1"})).unwrap()
    }

    #[test]
    fn the_budget_counts_entries_as_json_escapes_them() {
        // Ten bytes of text, sixty once escaped, plus quotes and a comma.
        let entries = ["\u{1}".repeat(10), "\u{1}".repeat(10)];
        assert_eq!(fitting(0, &entries, 63), 1);
        assert_eq!(fitting(0, &entries, 125), 1);
        assert_eq!(fitting(0, &entries, 126), 2);
        assert_eq!(fitting(100, &entries, 99), 0);
    }

    #[test]
    fn a_next_cursor_must_match_has_more_and_move() {
        assert_eq!(check_cursor(None, false, Some("a")), Ok(()));
        assert_eq!(check_cursor(Some("b"), true, Some("a")), Ok(()));
        assert_eq!(
            check_cursor(Some("a"), true, Some("a")),
            Err(STALLED.into())
        );
        for (next, more) in [(None, true), (Some("b"), false), (Some(""), true)] {
            assert!(check_cursor(next, more, None).is_err(), "{next:?} {more}");
        }
        assert!(check_cursor(Some(&"a".repeat(MAX_CURSOR + 1)), true, None).is_err());
    }

    #[test]
    fn a_plan_clamps_the_limit_and_keeps_each_parts_cursor() {
        let plan = Plan::new(TaskHistory {
            limit: Some(9_999),
            export_cursor: Some("e1".into()),
            ..call()
        })
        .unwrap();
        assert_eq!(plan.limit, orbit_proto::rpc::TASK_HISTORY_MAX_LIMIT);
        assert_eq!(plan.export, Some(Some("e1".into())));
        assert_eq!(plan.children, Some(None));
        let plan = Plan::new(TaskHistory {
            limit: Some(0),
            include_children: false,
            ..call()
        })
        .unwrap();
        assert_eq!(plan.limit, 1);
        assert_eq!(plan.children, None);
    }
}

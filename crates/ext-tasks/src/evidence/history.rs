//! `task:history` (`GET /api/v1/tasks/{task}/history`): the temporary conversation history of a task's attempts, one
//! bounded page at a time (ADR 0279, `task/history`).
//!
//! An attempt is one kept conversation of one of the task's agents (`task_agent_conversations`): a first round, a
//! correction round or a conflict round. Each attempt shows its stored export, the message content and tool activity
//! Station captured, and every child thread captured under it, with one availability state each:
//!
//! - `archived` once `task:archive` deleted the task's history (`tasks.archived_at`), whatever is stored;
//! - `unavailable` when no export was stored for the attempt;
//! - otherwise the stored capture status, `complete` or `incomplete`, with its `reason` and `omitted` description.
//!
//! The read needs the Gateway access of the other task reads that show the Hub's state, since it shows conversation
//! content. It is strictly passive and scoped to the requested task: a top-level task shows the attempts of its own
//! agents, its subtasks' included, and a subtask only those of its own agents, as its `task:show` evidence does. Every
//! row is reached through the task's own `task_agents`, so an attempt of a sibling task or another task group is never
//! read; naming one answers `404 not_found`, as an unknown attempt does.

use orbit_extension::{Caller, Host, HostResult, Refusal};
use serde_json::{Map, Value, json};

use crate::conversations::{self, AttemptScope, StoredExport};
use crate::deliverable::Errors;
use crate::tasks;

/// Attempts a page holds when `limit` is absent.
pub(crate) const PAGE_DEFAULT: usize = 5;
/// The most attempts a page holds.
pub(crate) const PAGE_MAX: usize = 20;

/// The arguments of `task:history`, as query strings or tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Args {
    /// One attempt only: its ID, `attempts[].id`.
    pub attempt: Option<i64>,
    pub limit: usize,
    /// The last attempt of the previous page.
    pub after: Option<i64>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            attempt: None,
            limit: PAGE_DEFAULT,
            after: None,
        }
    }
}

impl Args {
    pub(crate) fn parse(args: &Map<String, Value>) -> Result<Self, Refusal> {
        let mut e = Errors::default();
        let mut parsed = Self::default();
        for (key, value) in args {
            match key.as_str() {
                "attempt" => match tasks::whole(value) {
                    Some(id) if id >= 1 => parsed.attempt = Some(id),
                    _ => e.add("attempt", "must be an attempt ID, a whole number from 1"),
                },
                "limit" => match tasks::whole(value).and_then(|n| usize::try_from(n).ok()) {
                    Some(n @ 1..=PAGE_MAX) => parsed.limit = n,
                    _ => e.add("limit", format!("must be between 1 and {PAGE_MAX}")),
                },
                "cursor" => match value.as_str().and_then(tasks::decode_cursor) {
                    Some(id) => parsed.after = Some(id),
                    None => e.add("cursor", "is not a cursor from meta.next_cursor"),
                },
                _ => e.add(key.clone(), "is not a task:history argument"),
            }
        }
        e.finish()?;
        Ok(parsed)
    }
}

/// Proof that the caller may read conversation content: only [`authorize`] makes one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Authorized(());

/// Conversation content needs the Gateway access the lifecycle commands and the Hub's task state need.
pub(crate) async fn authorize(host: &dyn Host, caller: &Caller) -> HostResult<Authorized> {
    if host.gateway_access(caller).await? {
        Ok(Authorized(()))
    } else {
        Err(Refusal::new(
            403,
            "node_access.required",
            "Reading a task's conversation history needs Gateway access.",
        ))
    }
}

/// `task:history`: one page of task `id`'s attempts, as `{"data": {...}, "meta": {"next_cursor"}}`.
pub(crate) async fn read(_: Authorized, id: i64, args: &Args) -> HostResult<Value> {
    let row = tasks::find(id).await?;
    let (group, work, archived_at) = match row.parent_id {
        Some(parent) => (parent, Some(row.id), tasks::find(parent).await?.archived_at),
        None => (row.id, None, row.archived_at),
    };
    let mut attempts = conversations::attempts(AttemptScope {
        group,
        work,
        attempt: args.attempt,
        after: args.after,
        limit: args.limit + 1,
    })
    .await?;
    if let Some(attempt) = args.attempt
        && attempts.is_empty()
    {
        return Err(Refusal::new(
            404,
            "not_found",
            format!("attempt {attempt} is not an attempt of task {id}"),
        ));
    }
    let next = if attempts.len() > args.limit {
        attempts.truncate(args.limit);
        attempts
            .last()
            .map(|attempt| tasks::encode_cursor(attempt.id))
    } else {
        None
    };
    let archived = archived_at.is_some();
    let children = if archived {
        Vec::new()
    } else {
        let ids: Vec<i64> = attempts.iter().map(|attempt| attempt.id).collect();
        conversations::child_exports(&ids).await?
    };
    let views = attempts
        .iter()
        .map(|attempt| {
            json!({
                "id": attempt.id,
                "agent_id": attempt.agent_id,
                "role": attempt.role,
                "subtask_id": (attempt.scope_id != group).then_some(attempt.scope_id),
                "conn": conversations::conn_view(&attempt.environment_id, &attempt.thread_id),
                "provider": attempt.provider,
                "model": attempt.model,
                "effort": attempt.effort,
                "accepted_at": attempt.accepted_at,
                "history": history(if archived { Shown::Archived } else { Shown::Stored(attempt.export.as_ref()) }),
                "children": children
                    .iter()
                    .filter(|child| child.attempt == attempt.id)
                    .map(|child| json!({
                        "conn": conversations::conn_view(&child.environment_id, &child.child_thread_id),
                        "history": history(if archived { Shown::Archived } else { Shown::Stored(Some(&child.export)) }),
                    }))
                    .collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({
        "data": {
            "task_id": id,
            "archived_at": tasks::time(archived_at),
            "attempts": views,
        },
        "meta": {"next_cursor": next},
    }))
}

/// What a read may show of one export.
#[derive(Clone, Copy)]
enum Shown<'a> {
    /// The task is archived: nothing, whatever is stored.
    Archived,
    /// The stored export, or `None` when there is none.
    Stored(Option<&'a StoredExport>),
}

/// One export's availability and content.
fn history(shown: Shown<'_>) -> Value {
    let empty = |status: &str| {
        json!({
            "status": status,
            "reason": null,
            "omitted": null,
            "envelope_version": null,
            "exported_at": null,
            "messages": null,
            "tool_activity": null,
        })
    };
    match shown {
        Shown::Archived => empty("archived"),
        Shown::Stored(None) => empty("unavailable"),
        Shown::Stored(Some(export)) => json!({
            "status": export.status,
            "reason": export.reason,
            "omitted": export.omitted.as_deref().map(stored_json),
            "envelope_version": export.envelope_version,
            "exported_at": export.exported_at,
            "messages": stored_json(&export.messages),
            "tool_activity": stored_json(&export.tool_activity),
        }),
    }
}

/// Station hands over JSON; text that is not JSON is shown as the text it is.
fn stored_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

#[cfg(test)]
mod tests;

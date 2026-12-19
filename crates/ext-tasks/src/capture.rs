//! The teardown capture: before `task:complete` or `task:cancel` destroys a task instance, the Hub keeps one redacted
//! export of each recorded conversation of the task and of the threads each delegated to directly, in its temporary
//! history ([`crate::archive::history`]), so an ended task stays debuggable after its task instance is gone.
//!
//! The capture is best effort and never holds up the end:
//!
//! - it runs only on a task instance that is awake already, and never wakes one;
//! - one fixed deadline ([`DEADLINE`]) covers the whole capture, every conversation and child thread together, and
//!   each thread reads at most [`MAX_PAGES`] pages, [`MAX_THREAD_BYTES`] of entries and, for a conversation,
//!   [`MAX_CHILDREN`] delegated threads; a cursor that does not move stops the thread;
//! - an attempt already stored `complete` is skipped, and a write never replaces a `complete` capture, so a teardown
//!   retry never erases what an earlier attempt kept;
//! - whatever fails or runs out is stored `incomplete` with a safe, fixed reason; a conversation nothing could be read
//!   of is stored `incomplete` with no entries and a `capture_unavailable` or `capture_timed_out` reason;
//! - no failure, refusal or timeout here is returned to the caller.
//!
//! A child thread is kept only when Conn lists it under the conversation's own environment and thread
//! (`delegated_from`) and its export, when it names a parent, names the same one; any other child is left out.

use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use orbit_extension::{Host, HostResult};
use orbit_proto::conn::{DelegatedFrom, HistoryChild, HistoryItem, TASK_HISTORY_VERSION};
use orbit_proto::rpc::{TaskHistory, TaskHistoryReply, TaskHistoryStatus};
use serde_json::json;
use tokio::time::Instant;

use crate::archive::history::{self, Capture, Export};
use crate::conversations::{self, Attempt, AttemptScope};
use crate::store::{Row, sql};

/// The whole teardown capture of one task ends within this.
pub(crate) const DEADLINE: Duration = Duration::from_secs(60);
/// Pages one thread's capture reads at most.
pub(crate) const MAX_PAGES: usize = 64;
/// JSON-encoded entries one thread's capture keeps at most.
pub(crate) const MAX_THREAD_BYTES: usize = 8 * 1024 * 1024;
/// Delegated threads one conversation's capture keeps at most.
pub(crate) const MAX_CHILDREN: usize = 32;
/// Conversations one task's capture reads at most, newest first.
const MAX_ATTEMPTS: usize = 256;
const ATTEMPT_PAGE: usize = 64;

pub(crate) const UNAVAILABLE: &str =
    "capture_unavailable: the task history could not be read before the task instance was removed";
pub(crate) const TIMED_OUT: &str =
    "capture_timed_out: the teardown capture deadline passed before the whole history was read";
pub(crate) const PAGE_LIMIT: &str =
    "capture_page_limit: the history has more pages than a teardown capture reads";
pub(crate) const BYTE_LIMIT: &str =
    "capture_byte_limit: the history is larger than a teardown capture keeps";
pub(crate) const CHILD_LIMIT: &str =
    "capture_child_limit: the thread delegated to more threads than a teardown capture keeps";
pub(crate) const STALLED: &str =
    "capture_cursor_stalled: Conn returned a cursor that did not move, so the capture stopped";
pub(crate) const MALFORMED: &str =
    "capture_malformed: Conn answered for another thread or another envelope version";
pub(crate) const CHILDREN_INCOMPLETE: &str =
    "capture_children_incomplete: a delegated thread's history could not be captured whole";
/// The reason of a page Conn marked incomplete without naming one.
const PAGE_INCOMPLETE: &str = "capture_page_incomplete: Conn left entries out of a page";

/// Captures the history of every recorded conversation of `task` on its awake task `instance` before `deadline`.
/// Never fails: every problem is logged and stored as an incomplete capture.
pub(crate) async fn teardown(host: &dyn Host, task: &Row, instance: u64, deadline: Instant) {
    if task.archived_at.is_some() {
        // The archive guards would refuse every write; nothing is read.
        return;
    }
    let attempts = match pending(task.id).await {
        Ok(attempts) => attempts,
        Err(error) => {
            tracing::warn!(
                task = task.id,
                code = error.code,
                "Could not list the task's conversations to capture"
            );
            return;
        }
    };
    for attempt in attempts.iter().rev() {
        if let Err(error) = conversation(host, instance, attempt, deadline).await {
            tracing::warn!(
                task = task.id,
                attempt = attempt.id,
                code = error.code,
                "Could not store a teardown capture"
            );
        }
    }
}

/// The task's recorded conversations whose stored capture is not `complete`, oldest first.
async fn pending(task: i64) -> HostResult<Vec<Attempt>> {
    let mut pending = Vec::new();
    let mut after = None;
    loop {
        let page = conversations::attempts(AttemptScope {
            group: task,
            work: None,
            attempt: None,
            after,
            limit: ATTEMPT_PAGE,
        })
        .await?;
        let Some(last) = page.last() else { break };
        after = Some(last.id);
        let full = page.len() == ATTEMPT_PAGE;
        pending.extend(page.into_iter().filter(|attempt| {
            attempt
                .export
                .as_ref()
                .is_none_or(|e| e.status != "complete")
        }));
        if !full {
            break;
        }
    }
    // Newest first under the cap: the last attempts are the ones a reader opens first.
    if pending.len() > MAX_ATTEMPTS {
        pending.drain(..pending.len() - MAX_ATTEMPTS);
    }
    Ok(pending)
}

/// Captures one conversation and the threads it delegated to directly.
async fn conversation(
    host: &dyn Host,
    instance: u64,
    attempt: &Attempt,
    deadline: Instant,
) -> HostResult<()> {
    let parent = DelegatedFrom {
        environment_id: attempt.environment_id.clone(),
        thread_id: attempt.thread_id.clone(),
    };
    let mut read = read(
        host,
        &parent.environment_id,
        instance,
        &parent.thread_id,
        Children::Read,
        deadline,
    )
    .await;
    let mut excluded = 0_u64;
    let mut children = BTreeSet::new();
    for child in std::mem::take(&mut read.children) {
        if related(&child, &parent) {
            children.insert(child.thread_id);
        } else {
            excluded += 1;
        }
    }
    if excluded > 0 {
        tracing::debug!(
            attempt = attempt.id,
            excluded,
            "Left out child threads Conn did not list under the conversation"
        );
    }
    let mut children_whole = read.children_problem.is_none();
    for child in &children {
        if stored_complete(attempt.id, &parent.environment_id, child).await? {
            continue;
        }
        let child_read = self::read(
            host,
            &parent.environment_id,
            instance,
            child,
            Children::Skip,
            deadline,
        )
        .await;
        if child_read
            .delegated_from
            .as_ref()
            .is_some_and(|named| *named != parent)
        {
            // The export names another parent than the listing did: not this conversation's child.
            tracing::debug!(
                attempt = attempt.id,
                "Left out a child thread whose export names another parent"
            );
            children_whole = false;
            continue;
        }
        if child_read.problem().is_some() {
            children_whole = false;
        }
        let stored = child_read
            .store(Target::Child {
                conversation: attempt.id,
                environment: &parent.environment_id,
                thread: child,
            })
            .await?;
        if !stored {
            tracing::debug!(
                attempt = attempt.id,
                "Kept a stored child capture over a lesser one"
            );
        }
    }
    if !children_whole && read.problem.is_none() {
        read.problem = Some(read.children_problem.unwrap_or(CHILDREN_INCOMPLETE).into());
    }
    read.excluded_children = excluded;
    read.store(Target::Conversation(attempt.id)).await?;
    Ok(())
}

/// Whether Conn listed `child` as delegated by exactly `parent`.
fn related(child: &HistoryChild, parent: &DelegatedFrom) -> bool {
    !child.thread_id.trim().is_empty()
        && child.thread_id != parent.thread_id
        && child.delegated_from.as_ref() == Some(parent)
}

async fn stored_complete(conversation: i64, environment: &str, child: &str) -> HostResult<bool> {
    Ok(sql(
        "SELECT status = 'complete' FROM task_conversation_child_exports
         WHERE conversation_id = ?1 AND environment_id = ?2 AND child_thread_id = ?3",
    )?
    .bind(conversation)
    .bind(environment)
    .bind(child)
    .scalar::<bool>()
    .await
    .map_err(crate::database_error)?
    .unwrap_or(false))
}

/// What one thread's capture read.
#[derive(Debug, Default)]
struct Read {
    items: Vec<HistoryItem>,
    bytes: usize,
    pages: usize,
    omitted_items: u64,
    oversized_items: Vec<String>,
    delegated_from: Option<DelegatedFrom>,
    /// Why the export is not whole: the first problem met.
    problem: Option<String>,
    children: Vec<HistoryChild>,
    /// Why the children list is not whole.
    children_problem: Option<&'static str>,
    excluded_children: u64,
}

impl Read {
    fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    fn fail(&mut self, reason: &str) {
        if self.problem.is_none() {
            self.problem = Some(reason.to_owned());
        }
    }

    /// Stores the capture under `target`; answers whether it is stored now ([`history`]).
    async fn store(&self, target: Target<'_>) -> HostResult<bool> {
        let messages =
            serde_json::to_string(&self.items).map_err(crate::workflow::store::invalid_record)?;
        let tool_activity = json!({"omitted_items": self.omitted_items}).to_string();
        let omitted = self.problem.as_ref().map(|_| {
            json!({
                "omitted_items": self.omitted_items,
                "oversized_items": self.oversized_items,
                "excluded_children": self.excluded_children,
                "pages_read": self.pages,
            })
        });
        let capture = match self.problem() {
            None => Capture::COMPLETE,
            Some(reason) => Capture {
                envelope_version: TASK_HISTORY_VERSION,
                status: TaskHistoryStatus::Incomplete,
                reason: Some(reason),
                omitted: omitted.as_ref(),
            },
        };
        let export = Export {
            messages: &messages,
            tool_activity: &tool_activity,
            capture,
        };
        match target {
            Target::Conversation(id) => history::store_export(id, export).await,
            Target::Child {
                conversation,
                environment,
                thread,
            } => history::store_child_export(conversation, environment, thread, export).await,
        }
    }
}

/// Where a capture is stored.
#[derive(Debug, Clone, Copy)]
enum Target<'a> {
    Conversation(i64),
    Child {
        conversation: i64,
        environment: &'a str,
        thread: &'a str,
    },
}

/// Whether a thread's capture reads the threads it delegated to: a conversation's does, a child's does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Children {
    Read,
    Skip,
}

/// What an export page leaves the export at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportNext {
    Done,
    More,
    /// The node kept the cursor it was given: ask again with it, without children.
    AgainWithoutChildren,
}

/// Pages one thread's export, and its children when `children` says so, until both end, a limit is met or `deadline`
/// passes.
async fn read(
    host: &dyn Host,
    environment: &str,
    instance: u64,
    thread: &str,
    children: Children,
    deadline: Instant,
) -> Read {
    let mut read = Read::default();
    let mut export_cursor: Option<String> = None;
    let mut export_done = false;
    let mut children_cursor: Option<String> = None;
    let mut children_done = children == Children::Skip;
    let mut seen_export = HashSet::new();
    let mut seen_children = HashSet::new();
    // The node returned the export cursor it was given: its next entry fits only an answer without children.
    let mut without_children = false;
    while !(export_done && children_done) {
        let interrupted = if read.pages >= MAX_PAGES {
            Some(PAGE_LIMIT)
        } else if Instant::now() >= deadline {
            Some(TIMED_OUT)
        } else {
            None
        };
        if let Some(reason) = interrupted {
            if !export_done {
                read.fail(reason);
            }
            if !children_done {
                read.children_problem.get_or_insert(reason);
            }
            break;
        }
        read.pages += 1;
        let include_children = !children_done && !without_children;
        without_children = false;
        let call = TaskHistory {
            instance_id: instance,
            thread_id: thread.to_owned(),
            include_export: !export_done,
            export_cursor: if export_done {
                None
            } else {
                export_cursor.clone()
            },
            include_children,
            children_cursor: if include_children {
                children_cursor.clone()
            } else {
                None
            },
            limit: None,
        };
        let outcome =
            match tokio::time::timeout_at(deadline, host.task_history(environment, call)).await {
                Ok(Ok(reply)) => Ok(reply),
                Ok(Err(error)) => {
                    tracing::debug!(code = error.code, "Conn did not answer a task history page");
                    Err(UNAVAILABLE)
                }
                Err(_) => Err(TIMED_OUT),
            };
        let reply = match outcome {
            Ok(reply) => reply,
            Err(reason) => {
                if !export_done {
                    read.fail(reason);
                }
                if !children_done {
                    read.children_problem.get_or_insert(reason);
                }
                break;
            }
        };
        if reply.version != TASK_HISTORY_VERSION || reply.thread_id != thread {
            read.fail(MALFORMED);
            if !children_done {
                read.children_problem.get_or_insert(MALFORMED);
            }
            break;
        }
        if !export_done {
            match page_export(
                &mut read,
                &reply,
                &mut export_cursor,
                &mut seen_export,
                if include_children {
                    Children::Read
                } else {
                    Children::Skip
                },
            ) {
                ExportNext::Done => export_done = true,
                ExportNext::More => {}
                ExportNext::AgainWithoutChildren => without_children = true,
            }
        }
        if include_children {
            children_done =
                page_children(&mut read, &reply, &mut children_cursor, &mut seen_children);
        }
    }
    read
}

/// Takes one export page of a call that read the children too when `children` says so.
fn page_export(
    read: &mut Read,
    reply: &TaskHistoryReply,
    cursor: &mut Option<String>,
    seen: &mut HashSet<String>,
    children: Children,
) -> ExportNext {
    if read.delegated_from.is_none() {
        read.delegated_from.clone_from(&reply.delegated_from);
    }
    if reply.status == TaskHistoryStatus::Incomplete {
        let reason = reply
            .reason
            .clone()
            .unwrap_or_else(|| PAGE_INCOMPLETE.into());
        read.fail(&reason);
    }
    read.omitted_items = read.omitted_items.saturating_add(reply.omitted_items);
    read.oversized_items
        .extend(reply.oversized_items.iter().cloned());
    for item in &reply.items {
        let size = serde_json::to_vec(item).map_or(usize::MAX, |bytes| bytes.len());
        if read.bytes.saturating_add(size) > MAX_THREAD_BYTES {
            read.fail(BYTE_LIMIT);
            return ExportNext::Done;
        }
        read.bytes += size;
        read.items.push(item.clone());
    }
    if !reply.export_has_more {
        return ExportNext::Done;
    }
    if reply.items.is_empty() && reply.export_next_cursor == *cursor {
        // The node kept the cursor: ask again for the export alone, once.
        if children == Children::Read {
            return ExportNext::AgainWithoutChildren;
        }
        read.fail(STALLED);
        return ExportNext::Done;
    }
    match &reply.export_next_cursor {
        Some(next) if Some(next) != cursor.as_ref() && seen.insert(next.clone()) => {
            *cursor = Some(next.clone());
            ExportNext::More
        }
        _ => {
            read.fail(STALLED);
            ExportNext::Done
        }
    }
}

/// Takes one children page; answers whether the children are done.
fn page_children(
    read: &mut Read,
    reply: &TaskHistoryReply,
    cursor: &mut Option<String>,
    seen: &mut HashSet<String>,
) -> bool {
    for child in &reply.children {
        if read.children.len() >= MAX_CHILDREN {
            read.children_problem.get_or_insert(CHILD_LIMIT);
            return true;
        }
        if read
            .children
            .iter()
            .all(|kept| kept.thread_id != child.thread_id)
        {
            read.children.push(child.clone());
        }
    }
    if !reply.children_has_more {
        return true;
    }
    match &reply.children_next_cursor {
        Some(next) if Some(next) != cursor.as_ref() && seen.insert(next.clone()) => {
            *cursor = Some(next.clone());
            false
        }
        _ => {
            read.children_problem.get_or_insert(STALLED);
            true
        }
    }
}

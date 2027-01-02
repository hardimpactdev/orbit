//! Timeline reads: the bounded thread, history pages, the outline, jump windows and the
//! transcript, each read row by row with the visibility rule and what a run fork inherits.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

use super::seek::{Direction, Timeline};
use crate::transcript::RowSink;
use crate::{
    HistoryAnchor, HistoryView, ThreadHistory, ThreadReadPage, ThreadReadQuery,
    ThreadReadSelection, ThreadReadView, history,
};

use super::read_thread::sort_messages_by_turn_items;
use super::receipts::{ReceiptOwner, latest_sequence};
use super::{StoreRead, StoreResult, entities, err, parse};

/// A thread's turn items in timeline order; served by `turn_items_in_order`.
pub(crate) const TRANSCRIPT_ITEMS_SQL: &str = "SELECT body FROM entities INDEXED BY turn_items_in_order WHERE thread_id = ?1 AND kind = 'turnItems' ORDER BY ordinal, id";
/// The visibility rule reads Stop requests from compact descriptors.
pub(crate) const TRANSCRIPT_INTERRUPTS_SQL: &str = "SELECT DISTINCT descriptor ->> '$.runId'
     FROM history_rows INDEXED BY history_stops WHERE thread_id = ?1 AND kind = 'turnItems'
     AND descriptor ->> '$.type' = 'run_interrupt_request'
     AND descriptor ->> '$.runId' IS NOT NULL";

/// `inheritedRunFork`: the source thread and run of a run fork that is not a side chat.
fn inherited_run_fork(thread: &Value) -> Option<(String, String)> {
    let forked = &thread["forkedFrom"];
    if forked["type"] != "run" || thread["lineage"]["sideChat"] == true {
        return None;
    }
    Some((
        forked["threadId"].as_str()?.to_owned(),
        forked["runId"].as_str()?.to_owned(),
    ))
}

/// `makeForkMarkerTurnItem`: the synthetic "Forked from conversation" item of a fork.
fn fork_marker(thread: &Value, source_id: &str, run_id: &str) -> Value {
    let id = thread["id"].as_str().unwrap_or_default();
    let created_at = thread["createdAt"].clone();
    json!({
        "id": format!("turn-item:fork:{id}"),
        "threadId": id,
        "runId": null,
        "nodeId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": 0,
        "status": "completed",
        "title": "Forked from conversation",
        "startedAt": null,
        "completedAt": created_at,
        "updatedAt": created_at,
        "type": "fork",
        "source": {"type": "run", "threadId": source_id, "runId": run_id},
        "targetThreadId": id,
    })
}

/// A fork inserts a marker between a source's inherited prefix and the child's own rows.
pub(super) enum Segment {
    Items {
        source: String,
        visibility: &'static str,
        rule: crate::visibility::Visibility,
        inherited: Option<Inherited>,
    },
    Marker {
        source: String,
        visibility: &'static str,
        item: Value,
    },
}

pub(super) struct Inherited {
    runs: std::collections::HashSet<String>,
    imported: bool,
}

impl Segment {
    pub(super) fn shows(&self, item: &Value) -> bool {
        match self {
            Self::Marker { .. } => true,
            Self::Items {
                rule, inherited, ..
            } => {
                rule.shows(item)
                    && inherited.as_ref().is_none_or(|prefix| {
                        item["runId"]
                            .as_str()
                            .map_or(prefix.imported, |run| prefix.runs.contains(run))
                    })
            }
        }
    }
}

impl StoreRead<'_> {
    fn control_rows(&self, thread: &str, kind: &str) -> StoreResult<Vec<Value>> {
        self.query_json(
            "SELECT descriptor FROM history_rows WHERE thread_id=?1 AND kind=?2
             ORDER BY first_seq",
            params![thread, kind],
        )
    }

    fn timeline(&self, thread: &Value) -> StoreResult<Timeline> {
        let id = thread["id"].as_str().unwrap_or_default();
        let mut segments = self.inherited_segments(thread)?;
        segments.push(Segment::Items {
            source: id.to_owned(),
            visibility: "local",
            rule: self.local_visibility(id)?,
            inherited: None,
        });
        Ok(Timeline(segments))
    }

    /// The visibility rule of a thread's own rows (its `local` segment).
    pub(super) fn local_visibility(&self, id: &str) -> StoreResult<crate::visibility::Visibility> {
        let hidden = |kind: &str| {
            self.query_json(
            "SELECT descriptor FROM history_rows INDEXED BY history_hidden
             WHERE thread_id=?1 AND kind=?2 AND descriptor ->> '$.status' IN ('queued','cancelled','rolled_back','superseded')",
            params![id,kind])
        };
        let runs = hidden("runs")?;
        let attempts = hidden("attempts")?;
        self.visibility(id, &runs, &attempts)
    }

    /// Index rows with their stored items in place (upstream's `materializeHistoryRows`).
    fn materialize_rows(&self, rows: Vec<Value>) -> StoreResult<Vec<Value>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'turnItems' AND id = ?2",
            )
            .map_err(err)?;
        rows.into_iter()
            .map(|mut row| {
                if !history::is_generated(&row["item"]) || row["item"].get("bytes").is_some() {
                    let source = row["sourceThreadId"].as_str().unwrap_or_default();
                    let id = row["sourceItemId"].as_str().unwrap_or_default();
                    let body: String = stmt
                        .query_row(params![source, id], |r| r.get(0))
                        .map_err(err)?;
                    row["item"] = parse(body)?;
                }
                Ok(row)
            })
            .collect()
    }

    /// `buildBoundedThreadProjection` on indexed reads: the newest window of the thread and
    /// what it needs, with only the window's bodies, the open requests and the kept messages
    /// read. `None` for an unknown or deleted thread.
    pub(crate) fn bounded_thread(
        &self,
        thread_id: &str,
    ) -> StoreResult<Option<crate::history::Bounded>> {
        let Some((thread, activity_at)) = self.live_thread(thread_id)? else {
            return Ok(None);
        };
        let timeline = self.timeline(&thread)?;
        let mut index = timeline.neighbors(
            self.conn,
            None,
            Direction::Older,
            HistoryView::Timeline,
            history::PAGE_POLICY.max_turn_items,
        )?;
        index.reverse();
        let mut control = json!({"thread":thread,"updatedAt":activity_at});
        for kind in ["providerSessions", "providerThreads", "contextTransfers"] {
            control[kind] = Value::Array(entities(self.conn, thread_id, kind)?);
        }
        // The current and live runs remain even when the tail contains only work.
        control["runs"] = Value::Array(self.query_json(
            "SELECT descriptor FROM history_rows WHERE thread_id=?1 AND kind='runs' AND id IN (
                SELECT id FROM history_rows WHERE thread_id=?1 AND kind='runs'
                    AND kind NOT IN ('turnItems','messages') AND descriptor ->> '$.status' IN ('queued','preparing','starting','running','waiting')
                UNION ALL SELECT id FROM (SELECT id FROM history_rows WHERE thread_id=?1 AND kind='runs'
                    ORDER BY ordinal DESC, first_seq DESC LIMIT 1))
             ORDER BY first_seq",[thread_id])?);
        control["runtimeRequests"] = Value::Array(self.query_json(
            "SELECT descriptor FROM history_rows WHERE thread_id=?1 AND kind='runtimeRequests'
             AND kind NOT IN ('turnItems','messages') AND descriptor ->> '$.status'='pending'",
            [thread_id],
        )?);
        let pending = history::pending_request_ids(&control);
        let candidates = history::cohort_runs(&control, &index);
        let dependencies = self.query_json(
            "SELECT descriptor FROM history_rows INDEXED BY history_stops WHERE thread_id=?1
                AND kind='turnItems' AND descriptor ->> '$.type'='run_interrupt_request'
                AND descriptor ->> '$.runId' IN (SELECT value FROM json_each(?3))
              UNION ALL
              SELECT descriptor FROM history_rows INDEXED BY history_questions WHERE thread_id=?1 AND kind='turnItems'
                AND descriptor ->> '$.type' IN ('user_input_request','approval_request')
                AND descriptor ->> '$.requestId' IN (SELECT value FROM json_each(?2))",
            params![thread_id,json!(pending).to_string(),json!(candidates).to_string()])?;
        // The cursor identifies a version of this timeline. Activity elsewhere advances
        // the stream watermark, but does not invalidate this cached history prefix.
        let sequence = self.history_revision(&control["thread"])?;
        let window = history::select_window(&control, &index, &dependencies, sequence);
        drop(index);
        let cohort = history::cohort_runs(&control, &window.rows);
        let rows = self.materialize_rows(window.rows)?;
        let dependency_ids: Vec<_> = dependencies
            .iter()
            .filter(|item| {
                history::is_retained_dependency(item, &pending)
                    && (item["type"] != "run_interrupt_request"
                        || cohort.iter().any(|id| item["runId"] == *id))
                    && !rows.iter().any(|row| {
                        row["visibility"] == "local" && row["sourceItemId"] == item["id"]
                    })
            })
            .map(|item| &item["id"])
            .collect();
        // Sort only the selected keys. A plain ORDER BY ordinal makes SQLite scan
        // turn_items_in_order and probe every body in the thread.
        let dependencies = self.query_json(
            "SELECT body FROM entities WHERE thread_id=?1 AND kind='turnItems'
             AND id IN (SELECT value FROM json_each(?2)) ORDER BY +ordinal,id",
            params![thread_id, json!(dependency_ids).to_string()],
        )?;
        let turn_items = history::window_turn_items(&control["thread"]["id"], &rows, dependencies);
        self.hydrate_control(thread_id, &mut control, &cohort, &turn_items)?;
        let mut messages = self.bounded_messages(thread_id, &timeline, &control, &turn_items)?;
        sort_messages_by_turn_items(&mut messages, &turn_items);
        let latest_local_turn_ordinal = self
            .conn
            .prepare_cached(
                "SELECT MAX(ordinal) FROM entities WHERE thread_id = ?1 AND kind = 'turnItems'",
            )
            .map_err(err)?
            .query_row([thread_id], |row| row.get::<_, Option<i64>>(0))
            .map_err(err)?
            .and_then(|n| u64::try_from(n).ok());
        Ok(Some(history::Bounded {
            projection: history::finish(control, rows, turn_items, messages),
            history_cursor: window.next_cursor,
            has_more_history: window.has_more_history,
            latest_local_turn_ordinal,
        }))
    }

    /// Select and hydrate canonical messages for a bounded snapshot using compact descriptors
    /// first, trimming older finalized duplicates only when their visible turn item is
    /// recoverable through `/history`.
    fn bounded_messages(
        &self,
        thread_id: &str,
        timeline: &Timeline,
        control: &Value,
        turn_items: &[Value],
    ) -> StoreResult<Vec<Value>> {
        let (message_ids, run_ids) = history::message_scope(control, turn_items);
        let required: HashSet<&str> = message_ids.iter().map(String::as_str).collect();
        let queued_runs = history::queued_run_ids(control);

        let run_messages: Vec<history::MessageDescriptor> = if run_ids.is_empty() {
            Vec::new()
        } else {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT id, descriptor FROM history_rows INDEXED BY history_messages
                     WHERE thread_id = ?1 AND kind = 'messages'
                       AND descriptor ->> '$.runId' IN (SELECT value FROM json_each(?2))
                     ORDER BY first_seq",
                )
                .map_err(err)?;
            let rows = stmt
                .query_map(
                    params![thread_id, Value::from(run_ids).to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .map_err(err)?;
            let mut out = Vec::new();
            for row in rows {
                let (id, raw) = row.map_err(err)?;
                let descriptor = parse(raw)?;
                let streaming_val = descriptor.get("streaming");
                out.push(history::MessageDescriptor {
                    id,
                    run_id: descriptor["runId"].as_str().map(str::to_owned),
                    streaming: streaming_val.and_then(Value::as_i64) == Some(1)
                        || streaming_val.and_then(Value::as_bool) == Some(true),
                    known_finalized: streaming_val.is_some(),
                    special: descriptor["special"].as_i64() == Some(1)
                        || descriptor["special"].as_bool() == Some(true),
                    bytes: descriptor["bytes"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(0),
                });
            }
            out
        };

        let selected_run_ids = if history::run_messages_fit(&run_messages, &required, &queued_runs)
        {
            run_messages.into_iter().map(|m| m.id).collect()
        } else {
            let candidate_ids =
                history::trimmable_candidate_ids(&run_messages, &required, &queued_runs);
            let recoverable: HashSet<String> = if candidate_ids.is_empty() {
                HashSet::new()
            } else {
                let local = timeline.0.last();
                self.query_json(
                    "SELECT descriptor FROM history_rows INDEXED BY history_turn_item_messages
                     WHERE thread_id = ?1 AND kind = 'turnItems'
                       AND descriptor ->> '$.type' IN ('user_message', 'assistant_message')
                       AND descriptor ->> '$.messageId' IS NOT NULL
                       AND descriptor ->> '$.messageId' IN (SELECT value FROM json_each(?2))",
                    params![thread_id, json!(candidate_ids).to_string()],
                )?
                .into_iter()
                .filter(|item| {
                    !matches!(
                        item["status"].as_str(),
                        Some("pending" | "running" | "waiting")
                    ) && local.is_some_and(|segment| segment.shows(item))
                })
                .filter_map(|item| item["messageId"].as_str().map(str::to_owned))
                .collect()
            };
            history::select_bounded_run_messages(
                &run_messages,
                &required,
                &queued_runs,
                &recoverable,
            )
        };
        drop(required);

        let mut hydrate_ids = Vec::with_capacity(message_ids.len() + selected_run_ids.len());
        let mut seen = HashSet::new();
        for id in message_ids.into_iter().chain(selected_run_ids) {
            if seen.insert(id.clone()) {
                hydrate_ids.push(id);
            }
        }
        self.query_json(
            "SELECT body FROM entities WHERE thread_id=?1 AND kind='messages' AND id IN (
                SELECT value FROM json_each(?2)
                UNION ALL
                SELECT id FROM history_rows INDEXED BY history_special_messages WHERE thread_id=?1 AND kind='messages'
                  AND descriptor ->> '$.special'=1
             ) ORDER BY first_seq",
            params![thread_id, Value::from(hydrate_ids).to_string()],
        )
    }

    /// Load the live records, the runs represented in this window and their dependencies.
    fn hydrate_control(
        &self,
        thread_id: &str,
        control: &mut Value,
        cohort: &[String],
        turn_items: &[Value],
    ) -> StoreResult<()> {
        let scope = json!(cohort).to_string();
        let ids = |rows: &Value| {
            let ids: Vec<_> = rows
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| &row["id"])
                .collect();
            json!(ids).to_string()
        };
        let hydrate = |kind: &str, keys: &str| {
            self.query_json(
                "SELECT body FROM entities WHERE thread_id=?1 AND kind=?2
                 AND id IN (SELECT value FROM json_each(?3)) ORDER BY first_seq",
                params![thread_id, kind, keys],
            )
        };
        control["runs"] = Value::Array(hydrate("runs", &scope)?);
        // Select keys on compact rows. Only the matching cohort and live rows reach
        // the primary table, even when a node or checkpoint carries a large result.
        for kind in [
            "attempts",
            "runtimeRequests",
            "nodes",
            "providerTurns",
            "subagents",
            "checkpoints",
            "checkpointScopes",
        ] {
            let owners = if kind == "providerTurns" {
                ids(&control["attempts"])
            } else {
                scope.clone()
            };
            let nodes = if kind == "subagents" {
                ids(&control["nodes"])
            } else {
                "[]".to_owned()
            };
            let selected = self.query_json(
                "SELECT body FROM entities WHERE thread_id=?1 AND kind=?2 AND id IN (
                    SELECT id FROM history_rows INDEXED BY history_cohort
                      WHERE thread_id=?1 AND kind=?2 AND kind NOT IN ('turnItems','messages')
                      AND (CASE WHEN kind='providerTurns' THEN descriptor ->> '$.runAttemptId'
                           ELSE descriptor ->> '$.runId' END) IN (SELECT value FROM json_each(?3))
                    UNION ALL
                    SELECT id FROM history_rows INDEXED BY history_active
                      WHERE thread_id=?1 AND kind=?2 AND kind NOT IN ('checkpoints','checkpointScopes')
                      AND kind NOT IN ('turnItems','messages')
                      AND descriptor ->> '$.status' IN ('pending','starting','running','waiting')
                      AND (kind!='providerTurns' OR descriptor ->> '$.status'!='pending')
                    UNION ALL
                    SELECT id FROM history_rows WHERE thread_id=?1 AND kind=?2
                      AND kind IN ('checkpoints','checkpointScopes') AND descriptor ->> '$.runId' IS NULL
                    UNION ALL
                    SELECT id FROM history_rows INDEXED BY history_node WHERE thread_id=?1
                      AND kind='subagents' AND ?2='subagents'
                      AND descriptor ->> '$.parentNodeId' IN (SELECT value FROM json_each(?4))
                ) ORDER BY first_seq",
                params![thread_id, kind, owners, nodes],
            )?;
            control[kind] = Value::Array(selected);
        }
        for kind in ["plans", "contextHandoffs"] {
            let field = if kind == "plans" {
                "planId"
            } else {
                "contextHandoffId"
            };
            let visible: Vec<_> = turn_items
                .iter()
                .filter_map(|item| item[field].as_str())
                .collect();
            let details = self.query_json(
                "SELECT descriptor FROM history_rows WHERE thread_id=?1 AND kind=?2 AND (
                   id IN (SELECT value FROM json_each(?3)) OR descriptor ->> '$.status' IN ('active','pending','ready')
                   OR (descriptor ->> '$.kind'='todo_list' AND descriptor ->> '$.runId' IN (SELECT value FROM json_each(?4)))
                 ) ORDER BY first_seq",params![thread_id,kind,json!(visible).to_string(),scope])?;
            control[kind] = Value::Array(details);
        }
        history::keep_details(control, turn_items);
        for kind in ["plans", "contextHandoffs"] {
            control[kind] = Value::Array(hydrate(kind, &ids(&control[kind]))?);
        }
        if let Value::Object(map) = control {
            self.add_subagent_provider_threads(map)?;
        }
        Ok(())
    }

    fn history_revision(&self, thread: &Value) -> StoreResult<u64> {
        let id = thread["id"].as_str().unwrap_or_default();
        let mut revision = latest_sequence(self.conn, ReceiptOwner::Thread(id))?;
        let mut ancestor = inherited_run_fork(thread);
        let mut seen = std::collections::HashSet::from([id.to_owned()]);
        while let Some((id, _)) = ancestor {
            if !seen.insert(id.clone()) {
                break;
            }
            revision = revision.max(latest_sequence(self.conn, ReceiptOwner::Thread(&id))?);
            ancestor = self
                .stored_thread(&id)?
                .as_ref()
                .and_then(inherited_run_fork);
        }
        Ok(revision)
    }

    /// `getThreadHistoryPage` on indexed reads: only the page's bodies are read. `None` for an
    /// unknown or deleted thread.
    pub(crate) fn history_page(
        &self,
        thread_id: &str,
        sequence: u64,
        cursor: &crate::history::Cursor,
        through_entry_id: Option<&str>,
        view: crate::HistoryView,
    ) -> StoreResult<Option<Value>> {
        let Some((thread, _)) = self.live_thread(thread_id)? else {
            return Ok(None);
        };
        let timeline = self.timeline(&thread)?;
        let anchor = timeline.anchor(
            self.conn,
            Some(&cursor.source_thread),
            &cursor.source_item,
            HistoryView::Timeline,
        )?;
        let (key, anchor) = match anchor {
            Some((key, row)) => (Some(key), Some(row)),
            None => (timeline.cursor_key(self.conn, cursor)?, None),
        };
        let limit = match view {
            HistoryView::Messages => 100,
            _ if through_entry_id.is_some() => history::PAGE_POLICY.max_turn_items * 2,
            _ => history::PAGE_POLICY.max_turn_items,
        };
        let mut rows =
            timeline.neighbors(self.conn, key.as_ref(), Direction::Older, view, limit)?;
        rows.reverse();
        let boundary_in_view = anchor.as_ref().is_some_and(|row| match view {
            HistoryView::Messages => matches!(
                row["item"]["type"].as_str(),
                Some("user_message" | "assistant_message")
            ),
            HistoryView::Conversation => history::is_conversation_item(&row["item"]),
            HistoryView::Timeline => true,
        });
        if cursor.inclusive && boundary_in_view {
            rows.extend(anchor);
        }
        let has_newer = (!cursor.inclusive && boundary_in_view)
            || (key.is_some()
                && !timeline
                    .neighbors(self.conn, key.as_ref(), Direction::Newer, view, 0)?
                    .is_empty());
        let page = if view == HistoryView::Messages {
            history::messages(&rows, sequence)
        } else {
            history::page_rows(
                &rows,
                sequence,
                through_entry_id,
                view == HistoryView::Conversation,
            )
        };
        self.finish_page(thread_id, sequence, page, has_newer)
            .map(Some)
    }

    pub(crate) fn thread_outline(
        &self,
        thread_id: &str,
    ) -> StoreResult<Option<conn_contract::ThreadOutline>> {
        let Some((thread, _)) = self.live_thread(thread_id)? else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT descriptor ->> '$.runId' FROM history_rows WHERE thread_id=? AND kind='checkpoints'
             AND descriptor ->> '$.status'='ready' AND descriptor ->> '$.runId' IS NOT NULL
             AND descriptor ->> '$.files' > 0"
        ).map_err(err)?;
        let checkpoints = stmt
            .query_map([thread_id], |row| row.get(0))
            .map_err(err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(err)?;
        let mut outline = crate::outline::Markers::new(checkpoints);
        self.visible_rows(&thread, &mut outline)?;
        Ok(Some(conn_contract::ThreadOutline {
            snapshot_sequence: self.high_water(),
            markers: outline.markers,
        }))
    }

    /// Bounded read for `conn_thread_read`: scans compact descriptors through [`Self::visible_rows`]
    /// to assign global zero-based visible positions and select only the requested page, then
    /// materializes only those selected items, their message provenance, and the thread metadata.
    pub(crate) fn thread_read(
        &self,
        thread_id: &str,
        query: &ThreadReadQuery,
    ) -> StoreResult<Option<ThreadReadPage>> {
        let Some((thread, updated_at)) = self.live_thread(thread_id)? else {
            return Ok(None);
        };
        if !thread["deletedAt"].is_null() {
            return Ok(None);
        }
        let mut sink = ThreadReadSink::new(query.view, &query.selection);
        self.visible_rows(&thread, &mut sink)?;

        let mut item_stmt = self
            .conn
            .prepare_cached(
                "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'turnItems' AND id = ?2",
            )
            .map_err(err)?;
        let mut rows = Vec::with_capacity(sink.selected.len());
        let mut message_ids = Vec::new();
        let mut seen_messages = HashSet::new();
        for selected in sink.selected {
            let item = match selected.synthetic_item {
                Some(item) => item,
                None => {
                    let body: String = item_stmt
                        .query_row(
                            params![selected.source_thread_id, selected.source_item_id],
                            |row| row.get(0),
                        )
                        .map_err(err)?;
                    parse(body)?
                }
            };
            if matches!(
                item["type"].as_str(),
                Some("user_message" | "assistant_message")
            ) && let Some(message_id) = item["messageId"].as_str()
                && seen_messages.insert(message_id.to_owned())
            {
                message_ids.push(message_id.to_owned());
            }
            rows.push(json!({
                "position": selected.position,
                "visibility": selected.visibility,
                "sourceThreadId": selected.source_thread_id,
                "sourceItemId": selected.source_item_id,
                "item": item,
            }));
        }

        let mut messages = Vec::with_capacity(message_ids.len());
        if !message_ids.is_empty() {
            let mut msg_stmt = self
                .conn
                .prepare_cached(
                    "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'messages' AND id = ?2",
                )
                .map_err(err)?;
            for message_id in &message_ids {
                let Some(body) = msg_stmt
                    .query_row(params![thread_id, message_id], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()
                    .map_err(err)?
                else {
                    continue;
                };
                let message = parse(body)?;
                let mut meta = json!({
                    "id": message["id"],
                    "createdBy": message["createdBy"],
                    "creationSource": message["creationSource"],
                });
                if let Some(sender) = message.get("senderThreadId") {
                    meta["senderThreadId"] = sender.clone();
                }
                messages.push(meta);
            }
        }

        let run_count: usize = self
            .conn
            .prepare_cached(
                "SELECT COUNT(*) FROM history_rows INDEXED BY history_latest_run
                 WHERE thread_id = ?1 AND kind = 'runs'",
            )
            .map_err(err)?
            .query_row([thread_id], |row| row.get::<_, i64>(0))
            .map_err(err)?
            .max(0) as usize;
        let latest_run_id: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT id FROM history_rows INDEXED BY history_latest_run
                 WHERE thread_id = ?1 AND kind = 'runs'
                 ORDER BY ordinal DESC, first_seq DESC
                 LIMIT 1",
            )
            .map_err(err)?
            .query_row([thread_id], |row| row.get(0))
            .optional()
            .map_err(err)?;
        let active_run_id: Option<String> = {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT id, ordinal, first_seq FROM history_rows INDEXED BY history_active
                     WHERE thread_id = ?1 AND kind = 'runs'
                       AND kind NOT IN ('turnItems','messages')
                       AND descriptor ->> '$.status' IN ('preparing','starting','running','waiting')",
                )
                .map_err(err)?;
            let mut active_rows = stmt
                .query_map([thread_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(err)?;
            active_rows.sort_by_key(|(_, ordinal, first_seq)| ((*ordinal).max(0), *first_seq));
            active_rows.pop().map(|(id, _, _)| id)
        };
        let recent_run_ids: Vec<String> = if query.run_limit == 0 {
            Vec::new()
        } else {
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT id FROM history_rows INDEXED BY history_latest_run
                     WHERE thread_id = ?1 AND kind = 'runs'
                     ORDER BY ordinal DESC, first_seq ASC
                     LIMIT ?2",
                )
                .map_err(err)?;
            let limit = i64::try_from(query.run_limit).unwrap_or(i64::MAX);
            stmt.query_map(params![thread_id, limit], |row| row.get(0))
                .map_err(err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(err)?
        };

        let mut wanted_runs = Vec::new();
        let mut seen_runs = HashSet::new();
        for id in recent_run_ids
            .iter()
            .chain(latest_run_id.iter())
            .chain(active_run_id.iter())
        {
            if seen_runs.insert(id.as_str()) {
                wanted_runs.push(id.as_str());
            }
        }
        let hydrated_runs = if wanted_runs.is_empty() {
            Vec::new()
        } else {
            self.query_json(
                "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'runs'
                 AND id IN (SELECT value FROM json_each(?2)) ORDER BY first_seq",
                params![thread_id, json!(wanted_runs).to_string()],
            )?
        };
        let latest_run = latest_run_id
            .as_deref()
            .and_then(|id| hydrated_runs.iter().find(|run| run["id"] == id).cloned());
        let active_run = active_run_id
            .as_deref()
            .and_then(|id| hydrated_runs.iter().find(|run| run["id"] == id).cloned());
        let recent_set: HashSet<&str> = recent_run_ids.iter().map(String::as_str).collect();
        let mut recent_runs: Vec<Value> = hydrated_runs
            .into_iter()
            .filter(|run| run["id"].as_str().is_some_and(|id| recent_set.contains(id)))
            .collect();
        recent_runs.sort_by_key(|run| std::cmp::Reverse(run["ordinal"].as_u64().unwrap_or(0)));

        let mut seen_attempts = HashSet::new();
        let attempt_ids: Vec<&str> = recent_runs
            .iter()
            .chain(active_run.iter())
            .filter_map(|run| run["activeAttemptId"].as_str())
            .filter(|id| seen_attempts.insert(*id))
            .collect();
        let provider_turns = if attempt_ids.is_empty() {
            Vec::new()
        } else {
            self.query_json(
                "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'providerTurns'
                 AND id IN (
                     SELECT id FROM history_rows INDEXED BY history_cohort
                     WHERE thread_id = ?1 AND kind = 'providerTurns'
                       AND kind NOT IN ('turnItems','messages')
                       AND (CASE WHEN kind='providerTurns' THEN descriptor ->> '$.runAttemptId'
                            ELSE descriptor ->> '$.runId' END) IN (SELECT value FROM json_each(?2))
                 ) ORDER BY first_seq",
                params![thread_id, json!(attempt_ids).to_string()],
            )?
            .into_iter()
            .map(|turn| {
                json!({
                    "runAttemptId": turn["runAttemptId"],
                    "ordinal": turn["ordinal"],
                    "model": turn["model"],
                })
            })
            .collect()
        };

        let pending_rows = self.query_json(
            "SELECT descriptor FROM history_rows INDEXED BY history_active
             WHERE thread_id = ?1 AND kind = 'runtimeRequests'
               AND kind NOT IN ('turnItems','messages')
               AND descriptor ->> '$.status' = 'pending'
             ORDER BY first_seq",
            [thread_id],
        )?;
        let pending_request_count = pending_rows.len();
        let pending_ids: Vec<&str> = pending_rows
            .iter()
            .filter_map(|request| request["id"].as_str())
            .collect();
        // The item each request shows in, which holds its questions and names its run.
        let asked: HashMap<String, Value> = if pending_ids.is_empty() {
            HashMap::new()
        } else {
            self.query_json(
                "SELECT descriptor FROM history_rows INDEXED BY history_questions
                 WHERE thread_id = ?1 AND kind = 'turnItems'
                   AND descriptor ->> '$.type' IN ('user_input_request','approval_request')
                   AND descriptor ->> '$.requestId' IN (SELECT value FROM json_each(?2))",
                params![thread_id, json!(pending_ids).to_string()],
            )?
            .into_iter()
            .filter_map(|item| Some((item["requestId"].as_str()?.to_owned(), item)))
            .collect()
        };
        let pending_requests: Vec<Value> = pending_rows
            .iter()
            .map(|request| {
                let item = request["id"].as_str().and_then(|id| asked.get(id));
                if request["kind"] == "user_input"
                    && item.is_none_or(|item| item["type"] != "user_input_request")
                {
                    return Ok(None);
                }
                let mut pending = json!({"requestId": request["id"], "kind": request["kind"]});
                // An approval can wait without an item. Then it is the run at work that waits.
                let run = item
                    .and_then(|item| item["runId"].as_str())
                    .or_else(|| active_run.as_ref()?["id"].as_str());
                if let Some(run) = run {
                    pending["runId"] = json!(run);
                    // The run whose work waits, when that one only goes on with it.
                    pending["workRunId"] = json!(self.work_began(thread_id, run)?);
                }
                Ok(Some(pending))
            })
            .filter_map(Result::transpose)
            .collect::<StoreResult<_>>()?;
        let shell = self.stored_shell(thread_id)?.unwrap_or(Value::Null);

        let progress = self
            .conn
            .prepare_cached("SELECT observed_ms FROM thread_work_progress WHERE thread_id = ?1")
            .map_err(err)?
            .query_row([thread_id], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(err)?;
        Ok(Some(ThreadReadPage {
            last_work_progress_at: progress.map(conn_support::time::iso_from_millis),
            thread,
            updated_at,
            item_count: sink.item_count,
            run_count,
            latest_run,
            active_run,
            recent_runs,
            provider_turns,
            pending_request_count,
            pending_requests,
            rows,
            messages,
            has_more: sink.has_more,
            has_earlier: sink.has_earlier,
            pending_background_tasks: shell["pendingBackgroundTasks"].clone(),
        }))
    }

    pub(crate) fn thread_window(
        &self,
        thread_id: &str,
        target: &str,
    ) -> StoreResult<Option<Value>> {
        match self.adjacent(
            thread_id,
            &HistoryAnchor::Around(target.to_owned()),
            HistoryView::Timeline,
            true,
        )? {
            ThreadHistory::Page(page) => Ok(Some(page)),
            _ => Ok(None),
        }
    }

    pub(crate) fn history_window(
        &self,
        thread_id: &str,
        anchor: &HistoryAnchor,
        view: HistoryView,
    ) -> StoreResult<ThreadHistory> {
        self.adjacent(thread_id, anchor, view, false)
    }

    fn adjacent(
        &self,
        thread_id: &str,
        anchor: &HistoryAnchor,
        view: HistoryView,
        jump: bool,
    ) -> StoreResult<ThreadHistory> {
        let Some((thread, _)) = self.live_thread(thread_id)? else {
            return Ok(ThreadHistory::NotFound);
        };
        let timeline = self.timeline(&thread)?;
        let (id, around) = match anchor {
            HistoryAnchor::Around(id) => (id, true),
            HistoryAnchor::After(id) => (id, false),
        };
        let Some((key, row)) = timeline.anchor(self.conn, None, id, view)? else {
            return Ok(ThreadHistory::InvalidCursor);
        };
        if jump && row["item"]["type"] != "user_message" {
            return Ok(ThreadHistory::InvalidCursor);
        }
        let before = if around {
            timeline.neighbors(
                self.conn,
                Some(&key),
                Direction::Older,
                view,
                if jump { 24 } else { 100 },
            )?
        } else {
            vec![]
        };
        let after = timeline.neighbors(
            self.conn,
            Some(&key),
            Direction::Newer,
            view,
            if jump { 75 } else { 100 },
        )?;
        let sequence = self.high_water();
        let (page, has_newer) =
            history::adjacent(before, around.then_some(row), after, sequence, jump);
        self.finish_page(thread_id, sequence, page, has_newer)
            .map(ThreadHistory::Page)
    }

    fn finish_page(
        &self,
        thread_id: &str,
        sequence: u64,
        mut page: crate::history::Page,
        has_newer: bool,
    ) -> StoreResult<Value> {
        page.rows = self.materialize_rows(std::mem::take(&mut page.rows))?;
        let ids: Vec<Value> = page
            .rows
            .iter()
            .filter(|row| row["item"]["type"] == "subagent")
            .map(|row| row["item"]["subagentId"].clone())
            .collect();
        let subagents = self.query_json(
            "SELECT body FROM entities WHERE thread_id = ?1 AND kind = 'subagents'
             AND id IN (SELECT value FROM json_each(?2)) ORDER BY first_seq",
            params![thread_id, Value::from(ids).to_string()],
        )?;
        let mut body = history::page_body(thread_id, sequence, page, &subagents);
        body["hasNewer"] = json!(has_newer);
        Ok(body)
    }

    /// `GET /api/orchestration/threads/:threadId/transcript`, encoded: the thread's visible
    /// turn items read one at a time in timeline order, written straight into the JSON body.
    /// It stops at the first row that would make the file the client builds (the header line
    /// plus one line per item, upstream's `getThreadTranscript`) pass `limit` bytes, so a long
    /// thread never sits in memory whole. Only runs and attempts are read as a whole.
    ///
    /// A run fork that is not a side chat starts with the history it inherits, as upstream's
    /// `buildVisibleTurnItems`: the source's rows through the fork run (recursively for a fork
    /// of a fork), then the synthetic fork marker, then its own rows.
    pub(crate) fn thread_transcript(
        &self,
        thread_id: &str,
        environment_id: &str,
        limit: u64,
    ) -> StoreResult<crate::ThreadTranscript> {
        use crate::ThreadTranscript;
        let Some((thread, updated_at)) = self.live_thread(thread_id)? else {
            return Ok(ThreadTranscript::NotFound);
        };
        let (Some(id), Some(title)) = (thread["id"].as_str(), thread["title"].as_str()) else {
            return Err(format!("store: thread {thread_id} has no id or title"));
        };
        let header = crate::transcript::header_bytes([title, environment_id, id, &updated_at]);
        let mut out = crate::transcript::Rows::new(header, limit);
        if !out.fits() {
            return Ok(ThreadTranscript::TooLarge);
        }
        if !self.visible_rows(&thread, &mut out)? {
            return Ok(ThreadTranscript::TooLarge);
        }
        Ok(ThreadTranscript::Body(out.finish(
            id,
            title,
            &updated_at,
        )?))
    }

    /// A thread's visible timeline rows, read one at a time into `out`: what a run fork
    /// inherits, then the thread's own visible rows. `false` when the sink is full.
    pub(crate) fn visible_rows(&self, thread: &Value, out: &mut impl RowSink) -> StoreResult<bool> {
        self.read_segments(self.timeline(thread)?.0, out)
    }

    fn read_segments(&self, segments: Vec<Segment>, out: &mut impl RowSink) -> StoreResult<bool> {
        for segment in segments {
            let more = match segment {
                Segment::Items {
                    ref source,
                    visibility,
                    ..
                } => self.transcript_rows(source, visibility, out, |item| segment.shows(item))?,
                Segment::Marker {
                    source,
                    visibility,
                    item,
                } => out.push(visibility, json!(source), item["id"].clone(), item, None)?,
            };
            if !more {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn inherited_rows(
        &self,
        thread: &Value,
        out: &mut impl RowSink,
    ) -> StoreResult<bool> {
        self.read_segments(self.inherited_segments(thread)?, out)
    }

    fn inherited_segments(&self, thread: &Value) -> StoreResult<Vec<Segment>> {
        let mut segments = Vec::new();
        let Some((source, run)) = inherited_run_fork(thread) else {
            return Ok(segments);
        };
        let thread_id = thread["id"].as_str().unwrap_or_default();
        let created_at = thread["createdAt"].as_str().unwrap_or_default();
        let mut seen = vec![thread_id.to_owned()];
        self.transcript_inherited(&source, &run, created_at, &mut seen, &mut segments)?;
        let item = fork_marker(thread, &source, &run);
        segments.push(Segment::Marker {
            source,
            visibility: "synthetic",
            item,
        });
        Ok(segments)
    }

    /// The visibility rule of a thread, with its Stop requests when the rule needs them.
    fn visibility(
        &self,
        thread_id: &str,
        runs: &[Value],
        attempts: &[Value],
    ) -> StoreResult<crate::visibility::Visibility> {
        let mut rule = crate::visibility::Visibility::new(runs, attempts);
        if rule.needs_interrupts() {
            let mut stmt = self
                .conn
                .prepare_cached(TRANSCRIPT_INTERRUPTS_SQL)
                .map_err(err)?;
            let runs = stmt
                .query_map([thread_id], |row| row.get::<_, String>(0))
                .map_err(err)?
                .collect::<rusqlite::Result<_>>()
                .map_err(err)?;
            rule.set_interrupted(runs);
        }
        Ok(rule)
    }

    /// Writes a thread's turn items that `keep` accepts, in timeline order, one at a time.
    /// `false` when the limit stopped it.
    fn transcript_rows<S: RowSink>(
        &self,
        thread_id: &str,
        visibility: &str,
        out: &mut S,
        keep: impl Fn(&Value) -> bool,
    ) -> StoreResult<bool> {
        let mut stmt = self.conn.prepare_cached(S::ITEMS_SQL).map_err(err)?;
        let mut rows = stmt.query([thread_id]).map_err(err)?;
        while let Some(row) = rows.next().map_err(err)? {
            let text = row
                .get_ref(0)
                .map_err(err)?
                .as_str()
                .map_err(|e| format!("store: a stored row is not text: {e}"))?;
            let item: Value = serde_json::from_str(text)
                .map_err(|e| format!("store: a stored row is not JSON: {e}"))?;
            if !keep(&item) {
                continue;
            }
            // The stored text is the item's compact JSON; its line in the file is longer. A
            // row that cannot fit is refused before it is encoded.
            if !out.has_room(text.len() as u64) {
                return Ok(false);
            }
            let source_thread = item["threadId"].clone();
            let source_item = item["id"].clone();
            if !out.push(
                visibility,
                source_thread,
                source_item,
                item,
                Some(text.len()),
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `visibleTurnItemsThroughRun`: what a fork of `source` at `run_id`, made at
    /// `fork_created_at`, inherits. `seen` guards against a cycle, as upstream's `seenThreadIds`.
    fn transcript_inherited(
        &self,
        source_id: &str,
        run_id: &str,
        fork_created_at: &str,
        seen: &mut Vec<String>,
        out: &mut Vec<Segment>,
    ) -> StoreResult<()> {
        // A deleted source keeps its rows, and upstream still shows them in the fork.
        let Some(source) = self.stored_thread(source_id)? else {
            return Ok(());
        };
        let runs = self.control_rows(source_id, "runs")?;
        let Some(cutoff) = runs
            .iter()
            .find(|run| run["id"] == run_id)
            .and_then(|run| run["ordinal"].as_u64())
        else {
            return Ok(());
        };
        // The source's own inherited rows and its marker come first.
        if let Some((parent, parent_run)) = inherited_run_fork(&source)
            && !seen.contains(&parent)
        {
            seen.push(source_id.to_owned());
            let created_at = source["createdAt"].as_str().unwrap_or_default();
            self.transcript_inherited(&parent, &parent_run, created_at, seen, out)?;
            let item = fork_marker(&source, &parent, &parent_run);
            out.push(Segment::Marker {
                source: parent,
                visibility: "inherited",
                item,
            });
        }
        // `createInheritedTurnItemVisibility`: a later rollback does not hide inherited
        // history; a rolled-back run with a cancelled attempt counts as cancelled.
        let attempts = self.control_rows(source_id, "attempts")?;
        let cancelled: std::collections::HashSet<&str> = attempts
            .iter()
            .filter(|attempt| attempt["status"] == "cancelled")
            .filter_map(|attempt| attempt["runId"].as_str())
            .collect();
        let inherited_runs: Vec<Value> = runs
            .iter()
            .filter_map(|run| {
                if run["status"] != "rolled_back" {
                    return Some(run.clone());
                }
                let id = run["id"].as_str()?;
                cancelled.contains(id).then(|| {
                    let mut run = run.clone();
                    run["status"] = json!("cancelled");
                    run
                })
            })
            .collect();
        let rule = self.visibility(source_id, &inherited_runs, &attempts)?;
        // `forkInheritedRunOrdinals`: runs rolled back before the fork are not inherited.
        let runs = runs
            .iter()
            .filter(|run| {
                !(run["status"] == "rolled_back"
                    && run["completedAt"]
                        .as_str()
                        .is_some_and(|at| at < fork_created_at))
            })
            .filter(|run| {
                run["ordinal"]
                    .as_u64()
                    .is_some_and(|ordinal| ordinal <= cutoff)
            })
            .filter_map(|run| run["id"].as_str().map(str::to_owned))
            .collect();
        out.push(Segment::Items {
            source: source_id.to_owned(),
            visibility: "inherited",
            rule,
            inherited: Some(Inherited {
                runs,
                imported: source["historyOrigin"] == "v1_import",
            }),
        });
        Ok(())
    }
}

struct SelectedRow {
    position: usize,
    visibility: String,
    source_thread_id: String,
    source_item_id: String,
    synthetic_item: Option<Value>,
}

struct ThreadReadSink<'a> {
    view: ThreadReadView,
    selection: &'a ThreadReadSelection,
    item_count: usize,
    selected: VecDeque<SelectedRow>,
    has_more: bool,
    has_earlier: bool,
}

impl<'a> ThreadReadSink<'a> {
    fn new(view: ThreadReadView, selection: &'a ThreadReadSelection) -> Self {
        let capacity = match selection {
            ThreadReadSelection::ItemId(_) => 1,
            ThreadReadSelection::NewestFirst { limit, .. }
            | ThreadReadSelection::OldestFirst { limit, .. } => (*limit).min(100),
        };
        Self {
            view,
            selection,
            item_count: 0,
            selected: VecDeque::with_capacity(capacity),
            has_more: false,
            has_earlier: false,
        }
    }
}

impl RowSink for ThreadReadSink<'_> {
    const ITEMS_SQL: &'static str = crate::outline::ROWS;

    fn has_room(&self, _: u64) -> bool {
        true
    }

    fn push(
        &mut self,
        visibility: &str,
        source_thread_id: Value,
        source_item_id: Value,
        item: Value,
        item_bytes: Option<usize>,
    ) -> Result<bool, String> {
        let position = self.item_count;
        self.item_count += 1;
        let kind = item["type"].as_str().unwrap_or_default();
        let matches_view = match self.view {
            ThreadReadView::Activity => true,
            ThreadReadView::Messages => {
                matches!(kind, "user_message" | "assistant_message" | "proposed_plan")
            }
        };
        let make_entry = |item: Value| SelectedRow {
            position,
            visibility: visibility.to_owned(),
            source_thread_id: source_thread_id.as_str().unwrap_or_default().to_owned(),
            source_item_id: source_item_id.as_str().unwrap_or_default().to_owned(),
            synthetic_item: item_bytes.is_none().then_some(item),
        };
        match self.selection {
            ThreadReadSelection::ItemId(target) => {
                if source_item_id.as_str() == Some(target.as_str()) {
                    self.selected.push_back(make_entry(item));
                }
            }
            ThreadReadSelection::NewestFirst {
                after,
                before,
                limit,
            } => {
                let pos = i64::try_from(position).unwrap_or(i64::MAX);
                let in_bounds =
                    before.is_none_or(|b| (position as u64) < b) && after.is_none_or(|a| pos > a);
                if matches_view && in_bounds {
                    if *limit == 0 {
                        self.has_earlier = true;
                    } else {
                        if self.selected.len() == *limit {
                            self.selected.pop_front();
                            self.has_earlier = true;
                        }
                        self.selected.push_back(make_entry(item));
                    }
                }
            }
            ThreadReadSelection::OldestFirst { after, limit } => {
                if matches_view {
                    let pos = i64::try_from(position).unwrap_or(i64::MAX);
                    if pos <= *after {
                        self.has_earlier = true;
                    } else if self.selected.len() < *limit {
                        self.selected.push_back(make_entry(item));
                    } else {
                        self.has_more = true;
                    }
                }
            }
        }
        Ok(true)
    }
}

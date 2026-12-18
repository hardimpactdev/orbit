//! Store reads for Orbit's task history export (`crate::task_history`): a thread's own turn
//! items after a key, and its delegated children.

use rusqlite::params;
use serde_json::Value;

use super::{StoreRead, StoreResult, err, parse};
use crate::task_history::{CursorKind, ExportPage, Key, Next, TaskHistoryPage, decode_cursor};

/// A thread's own turn items after `(ordinal, id)`, in timeline order; served by
/// `turn_items_in_order`. Only rows stored under the thread: never a fork source's.
pub(crate) const TASK_EXPORT_SQL: &str =
    "SELECT ordinal, id, body FROM entities INDEXED BY turn_items_in_order
     WHERE thread_id = ?1 AND kind = 'turnItems' AND (ordinal, id) > (?2, ?3)
     ORDER BY ordinal, id";
/// The live threads delegated from `(environmentId, threadId)`, after an id; served by
/// `threads_by_delegated_parent`.
pub(crate) const TASK_CHILDREN_SQL: &str =
    "SELECT thread FROM threads INDEXED BY threads_by_delegated_parent
     WHERE json_extract(thread, '$.delegatedFrom.threadId') = ?1 AND deleted = 0 AND json_valid(thread)
       AND id > ?2
       AND json_extract(thread, '$.delegatedFrom.environmentId') = ?3
     ORDER BY id LIMIT ?4";

impl StoreRead<'_> {
    /// One export page of a live thread's own visible conversation.
    pub(crate) fn task_history_export(
        &self,
        thread_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> StoreResult<TaskHistoryPage> {
        let Some((thread, _)) = self.live_thread(thread_id)? else {
            return Ok(TaskHistoryPage::NotFound);
        };
        let after = match cursor {
            None => None,
            Some(cursor) => match decode_cursor(CursorKind::Export, thread_id, cursor) {
                Some(key) => Some(key),
                None => return Ok(TaskHistoryPage::InvalidCursor),
            },
        };
        let rule = self.local_visibility(thread_id)?;
        let mut page = ExportPage::new(limit);
        let (ordinal, id) = after
            .as_ref()
            .map_or((i64::MIN, ""), |key| (key.ordinal, key.id.as_str()));
        let mut stmt = self.conn.prepare_cached(TASK_EXPORT_SQL).map_err(err)?;
        let mut rows = stmt.query(params![thread_id, ordinal, id]).map_err(err)?;
        let mut more = false;
        while let Some(row) = rows.next().map_err(err)? {
            let key = Key {
                ordinal: row.get::<_, Option<i64>>(0).map_err(err)?.unwrap_or(0),
                id: row.get(1).map_err(err)?,
            };
            let text = row
                .get_ref(2)
                .map_err(err)?
                .as_str()
                .map_err(|e| format!("store: a stored row is not text: {e}"))?;
            let item: Value = serde_json::from_str(text)
                .map_err(|e| format!("store: a stored row is not JSON: {e}"))?;
            let next = if rule.shows(&item) {
                page.offer(key, &item)
            } else {
                page.skip(key)
            };
            if next == Next::Stop {
                more = true;
                break;
            }
        }
        Ok(TaskHistoryPage::Page(page.finish(
            thread_id,
            &thread,
            after.as_ref(),
            more,
        )))
    }

    /// One page of the live threads delegated from `thread_id` in `environment_id`, by id.
    pub(crate) fn task_history_children(
        &self,
        thread_id: &str,
        environment_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> StoreResult<TaskHistoryPage> {
        if self.live_thread(thread_id)?.is_none() {
            return Ok(TaskHistoryPage::NotFound);
        }
        let after = match cursor {
            None => String::new(),
            Some(cursor) => match decode_cursor(CursorKind::Children, thread_id, cursor) {
                Some(key) => key.id,
                None => return Ok(TaskHistoryPage::InvalidCursor),
            },
        };
        let take = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let threads: Vec<String> = self
            .conn
            .prepare_cached(TASK_CHILDREN_SQL)
            .map_err(err)?
            .query_map(params![thread_id, after, environment_id, take], |row| {
                row.get(0)
            })
            .map_err(err)?
            .collect::<rusqlite::Result<_>>()
            .map_err(err)?;
        let more = threads.len() > limit;
        let mut children = Vec::new();
        for thread in threads.into_iter().take(limit) {
            if let Some(child) = crate::task_history::child(&parse(thread)?) {
                children.push(child);
            }
        }
        let next = more
            .then(|| children.last()?["threadId"].as_str())
            .flatten()
            .map(|id| {
                crate::task_history::encode_cursor(
                    CursorKind::Children,
                    thread_id,
                    &Key {
                        ordinal: 0,
                        id: id.to_owned(),
                    },
                )
            });
        Ok(TaskHistoryPage::Page(serde_json::json!({
            "version": crate::task_history::TASK_HISTORY_VERSION,
            "threadId": thread_id,
            "environmentId": environment_id,
            "children": children,
            "nextCursor": next,
            "hasMore": more,
        })))
    }
}

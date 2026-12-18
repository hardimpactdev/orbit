//! Orbit's task history export: one redacted, ordered, paged copy of a task agent's own
//! conversation, and the threads it delegated to. Served on `GET /api/orbit/threads/{id}/export`
//! and `/children` (`conn-server`'s `routes/orbit.rs`). Contract: `docs/orbit-sidecar.md`.
//!
//! Three rules hold the export narrow:
//!
//! - **Output allowlist.** An entry is built field by field from [`project`]. Only user
//!   messages, assistant messages and proposed plans become entries; every other item (tool
//!   calls and their output, reasoning, file changes, secret, link and approval requests,
//!   notifications, errors) is omitted whole and only counted. A field is copied only when it
//!   is named here, and an enum field only when its value is a known literal.
//! - **Local only.** The thread's own stored rows, under its own visibility rule. A fork's
//!   inherited history and its fork marker are never exported.
//! - **Projected bytes.** A page's byte budget counts the redacted entries it sends, never
//!   the stored rows it reads, so an omitted payload of any size costs nothing.

use serde_json::{Map, Value, json};

/// The answer's shape version. A change to an entry's fields raises it.
pub const TASK_HISTORY_VERSION: u64 = 1;
/// Entries or children a page holds when the caller names no limit.
pub const TASK_HISTORY_DEFAULT_LIMIT: usize = 100;
/// The largest limit a caller may ask for.
pub const TASK_HISTORY_MAX_LIMIT: usize = 500;
/// Encoded bytes of entries a page holds. The first entry of a page is always taken, so an
/// entry larger than this cannot stall paging.
pub(crate) const MAX_PAGE_BYTES: usize = 1024 * 1024;
/// Stored rows one page reads at most, sent or omitted, so a long run of omitted rows is
/// read over several requests. A page can then be empty with `hasMore: true`.
pub(crate) const MAX_SCANNED_ROWS: usize = 2_000;
/// The longest cursor accepted.
const CURSOR_MAX_LENGTH: usize = 4_096;

/// The outcome of a task history read.
#[derive(Debug, PartialEq)]
pub enum TaskHistoryPage {
    /// The JSON answer.
    Page(Value),
    /// No such thread, or it was deleted.
    NotFound,
    /// The cursor is malformed, or was made for another thread or route.
    InvalidCursor,
}

/// Which route a cursor belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CursorKind {
    Export,
    Children,
}

impl CursorKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Export => "export",
            Self::Children => "children",
        }
    }
}

/// The key of the last row a page consumed: `(ordinal, id)` for an export, the child's id
/// (ordinal 0) for children.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) ordinal: i64,
    pub(crate) id: String,
}

pub(crate) fn encode_cursor(kind: CursorKind, thread_id: &str, key: &Key) -> String {
    let payload = json!({
        "v": 1, "k": kind.tag(), "t": thread_id, "o": key.ordinal, "i": key.id,
    });
    conn_support::base64::url_encode(payload.to_string().as_bytes())
}

/// The key a cursor names; `None` when it is malformed or made for another thread or route.
pub(crate) fn decode_cursor(kind: CursorKind, thread_id: &str, cursor: &str) -> Option<Key> {
    if cursor.is_empty() || cursor.len() > CURSOR_MAX_LENGTH {
        return None;
    }
    let bytes = conn_support::base64::url_decode(cursor)?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    if v["v"] != 1 || v["k"] != kind.tag() || v["t"] != thread_id {
        return None;
    }
    Some(Key {
        ordinal: v["o"].as_i64()?,
        id: v["i"].as_str().filter(|id| !id.is_empty())?.to_owned(),
    })
}

/// Copies `item[key]` into `out` when it is a string.
fn copy_text(out: &mut Map<String, Value>, item: &Value, key: &str) {
    if let Some(text) = item[key].as_str() {
        out.insert(key.to_owned(), Value::from(text));
    }
}

/// Copies `item[key]` into `out` when it is one of `known`.
fn copy_literal(out: &mut Map<String, Value>, item: &Value, key: &str, known: &[&str]) {
    if let Some(value) = item[key].as_str().filter(|v| known.contains(v)) {
        out.insert(key.to_owned(), Value::from(value));
    }
}

const STATUSES: &[&str] = &[
    "idle",
    "pending",
    "running",
    "waiting",
    "completed",
    "failed",
    "cancelled",
    "interrupted",
];
const ACTORS: &[&str] = &["user", "agent", "system"];
const INPUT_INTENTS: &[&str] = &[
    "turn_start",
    "queued_turn",
    "steer",
    "promoted_queued_to_steer",
];
const PHASES: &[&str] = &["commentary", "partial_answer", "final_answer"];

/// The exported entry of one stored turn item, or `None` when the item is not exported.
/// Built only from the fields named here: nothing else of the item reaches the answer.
pub(crate) fn project(item: &Value) -> Option<Value> {
    let (kind, role, text_key) = match item["type"].as_str()? {
        "user_message" => ("user_message", "user", "text"),
        "assistant_message" => ("assistant_message", "assistant", "text"),
        "proposed_plan" => ("proposed_plan", "assistant", "markdown"),
        _ => return None,
    };
    let mut out = Map::new();
    out.insert("itemId".into(), Value::from(item["id"].as_str()?));
    out.insert(
        "runId".into(),
        item["runId"].as_str().map_or(Value::Null, Value::from),
    );
    out.insert("type".into(), Value::from(kind));
    out.insert("role".into(), Value::from(role));
    copy_literal(&mut out, item, "status", STATUSES);
    copy_text(&mut out, item, "startedAt");
    copy_text(&mut out, item, "completedAt");
    copy_text(&mut out, item, "updatedAt");
    if item["textOmitted"] == true {
        out.insert("text".into(), Value::Null);
        out.insert("textOmitted".into(), Value::Bool(true));
    } else {
        let text = item[text_key].as_str().unwrap_or_default();
        out.insert("text".into(), Value::from(text));
    }
    match kind {
        "user_message" => {
            copy_literal(&mut out, item, "createdBy", ACTORS);
            copy_literal(&mut out, item, "inputIntent", INPUT_INTENTS);
            let attachments = item["attachments"].as_array().map_or(0, Vec::len);
            out.insert("attachmentCount".into(), Value::from(attachments));
        }
        "assistant_message" => {
            copy_literal(&mut out, item, "phase", PHASES);
            let attachments = item["attachments"].as_array().map_or(0, Vec::len);
            out.insert("attachmentCount".into(), Value::from(attachments));
            out.insert("streaming".into(), Value::Bool(item["streaming"] == true));
        }
        _ => {
            out.insert("streaming".into(), Value::Bool(item["streaming"] == true));
        }
    }
    Some(Value::Object(out))
}

/// The `delegatedFrom` of a thread record, cut to its two ids; `null` when it has none.
pub(crate) fn delegated_from(thread: &Value) -> Value {
    let from = &thread["delegatedFrom"];
    match (from["environmentId"].as_str(), from["threadId"].as_str()) {
        (Some(environment), Some(thread)) => {
            json!({"environmentId": environment, "threadId": thread})
        }
        _ => Value::Null,
    }
}

/// One child row of `/children`, from the child's thread record.
pub(crate) fn child(thread: &Value) -> Option<Value> {
    Some(json!({
        "threadId": thread["id"].as_str()?,
        "projectId": thread["projectId"].as_str().map_or(Value::Null, Value::from),
        "createdAt": thread["createdAt"].as_str().map_or(Value::Null, Value::from),
        "archived": thread["archivedAt"].as_str().is_some(),
        "delegatedFrom": delegated_from(thread),
    }))
}

/// Collects one export page from rows read in timeline order.
pub(crate) struct ExportPage {
    limit: usize,
    entries: Vec<Value>,
    bytes: usize,
    scanned: usize,
    omitted: usize,
    last: Option<Key>,
}

/// What the reader does after offering a row.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// The row was consumed; read on.
    Read,
    /// The page is full; the row was not consumed and is left for the next page.
    Stop,
}

impl ExportPage {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            entries: Vec::new(),
            bytes: 0,
            scanned: 0,
            omitted: 0,
            last: None,
        }
    }

    /// Offers the next visible row. An omitted row costs no bytes; an exported one costs its
    /// encoded entry plus a separator, and the first entry always fits.
    pub(crate) fn offer(&mut self, key: Key, item: &Value) -> Next {
        if self.scanned >= MAX_SCANNED_ROWS {
            return Next::Stop;
        }
        match project(item) {
            None => self.omitted += 1,
            Some(entry) => {
                if self.entries.len() >= self.limit {
                    return Next::Stop;
                }
                let cost = serde_json::to_vec(&entry).map_or(0, |e| e.len()) + 1;
                if !self.entries.is_empty() && self.bytes.saturating_add(cost) > MAX_PAGE_BYTES {
                    return Next::Stop;
                }
                self.bytes = self.bytes.saturating_add(cost);
                self.entries.push(entry);
            }
        }
        self.scanned += 1;
        self.last = Some(key);
        Next::Read
    }

    /// Counts a row the visibility rule hides, so the cursor moves past it.
    pub(crate) fn skip(&mut self, key: Key) -> Next {
        if self.scanned >= MAX_SCANNED_ROWS {
            return Next::Stop;
        }
        self.scanned += 1;
        self.last = Some(key);
        Next::Read
    }

    /// The answer. `more` is whether a row was left unread. Without a consumed row the
    /// caller's cursor stays the same.
    pub(crate) fn finish(
        self,
        thread_id: &str,
        thread: &Value,
        cursor: Option<&Key>,
        more: bool,
    ) -> Value {
        let next = more
            .then(|| self.last.as_ref().or(cursor))
            .flatten()
            .map(|key| encode_cursor(CursorKind::Export, thread_id, key));
        json!({
            "version": TASK_HISTORY_VERSION,
            "threadId": thread_id,
            "delegatedFrom": delegated_from(thread),
            "items": self.entries,
            "omittedItems": self.omitted,
            "nextCursor": next,
            "hasMore": more,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_history_projects_only_allowlisted_fields() {
        let user = json!({
            "id": "i1", "threadId": "t1", "runId": "r1", "type": "user_message",
            "status": "completed", "startedAt": "a", "completedAt": "b", "updatedAt": "c",
            "createdBy": "user", "creationSource": "web", "messageId": "m1",
            "inputIntent": "turn_start", "text": "hello",
            "context": {"files": [{"path": "/etc/secret", "text": "SECRET-CONTEXT"}]},
            "attachments": [{"name": "SECRET-NAME.png"}], "linkedSender": {"label": "SECRET"},
            "nativeItemRef": {"id": "SECRET-REF"}, "title": "SECRET-TITLE",
            "deferredWork": {"x": "SECRET"}, "toolSource": "SECRET",
        });
        assert_eq!(
            project(&user).unwrap(),
            json!({
                "itemId": "i1", "runId": "r1", "type": "user_message", "role": "user",
                "status": "completed", "startedAt": "a", "completedAt": "b", "updatedAt": "c",
                "text": "hello", "createdBy": "user", "inputIntent": "turn_start",
                "attachmentCount": 1,
            })
        );
        let assistant = json!({
            "id": "i2", "runId": null, "type": "assistant_message", "status": "SECRET-STATUS",
            "phase": "SECRET-PHASE", "text": "answer", "streaming": false,
            "providerThreadId": "SECRET",
        });
        assert_eq!(
            project(&assistant).unwrap(),
            json!({
                "itemId": "i2", "runId": null, "type": "assistant_message",
                "role": "assistant", "text": "answer", "attachmentCount": 0,
                "streaming": false,
            })
        );
        let plan = json!({"id": "i3", "type": "proposed_plan", "markdown": "# Plan",
            "planId": "SECRET", "streaming": true});
        assert_eq!(project(&plan).unwrap()["text"], "# Plan");
        let omitted = json!({"id": "i4", "type": "user_message", "text": "SECRET",
            "textOmitted": true});
        assert_eq!(project(&omitted).unwrap()["text"], Value::Null);
        assert_eq!(project(&omitted).unwrap()["textOmitted"], true);
        for kind in [
            "command_execution",
            "dynamic_tool",
            "reasoning",
            "file_change",
            "secret_request",
            "link_request",
            "approval_request",
            "user_input_request",
            "notification",
            "error",
            "system_notice",
            "fork",
            "subagent",
            "web_search",
            "file_search",
            "handoff",
            "compaction",
            "unknown_future_type",
        ] {
            let item = json!({"id": "x", "type": kind, "text": "SECRET", "output": "SECRET"});
            assert_eq!(project(&item), None, "{kind}");
        }
        // An item without an id is not exported.
        assert_eq!(project(&json!({"type": "user_message", "text": "x"})), None);
    }

    #[test]
    fn task_history_cursors_belong_to_one_thread_and_route() {
        let key = Key {
            ordinal: 7,
            id: "i7".into(),
        };
        let cursor = encode_cursor(CursorKind::Export, "t1", &key);
        assert_eq!(decode_cursor(CursorKind::Export, "t1", &cursor), Some(key));
        assert_eq!(decode_cursor(CursorKind::Export, "t2", &cursor), None);
        assert_eq!(decode_cursor(CursorKind::Children, "t1", &cursor), None);
        for bad in ["", "%%%", "e30", &"a".repeat(CURSOR_MAX_LENGTH + 1)] {
            assert_eq!(decode_cursor(CursorKind::Export, "t1", bad), None, "{bad}");
        }
    }

    #[test]
    fn task_history_page_counts_projected_bytes_not_stored_bytes() {
        let key = |n: i64| Key {
            ordinal: n,
            id: format!("i{n}"),
        };
        let mut page = ExportPage::new(10);
        // An omitted tool payload far past the budget costs nothing.
        let huge = json!({"id": "i0", "type": "command_execution",
            "output": "x".repeat(MAX_PAGE_BYTES * 3)});
        assert_eq!(page.offer(key(0), &huge), Next::Read);
        let message = |n: i64, len: usize| json!({"id": format!("i{n}"), "type": "assistant_message", "text": "y".repeat(len)});
        // The first entry always fits, even past the budget.
        assert_eq!(page.offer(key(1), &message(1, MAX_PAGE_BYTES)), Next::Read);
        assert_eq!(page.offer(key(2), &message(2, 10)), Next::Stop);
        let body = page.finish("t1", &json!({}), None, true);
        assert_eq!(body["items"].as_array().unwrap().len(), 1);
        assert_eq!(body["omittedItems"], 1);
        let next = body["nextCursor"].as_str().unwrap();
        assert_eq!(decode_cursor(CursorKind::Export, "t1", next), Some(key(1)));
    }

    #[test]
    fn task_history_page_of_only_omitted_rows_moves_the_cursor() {
        let mut page = ExportPage::new(10);
        let tool = json!({"id": "x", "type": "dynamic_tool"});
        for n in 0..MAX_SCANNED_ROWS {
            let key = Key {
                ordinal: n as i64,
                id: format!("i{n}"),
            };
            assert_eq!(page.offer(key, &tool), Next::Read);
        }
        let last = Key {
            ordinal: MAX_SCANNED_ROWS as i64 - 1,
            id: format!("i{}", MAX_SCANNED_ROWS - 1),
        };
        let extra = Key {
            ordinal: MAX_SCANNED_ROWS as i64,
            id: "extra".into(),
        };
        assert_eq!(page.offer(extra, &tool), Next::Stop);
        let body = page.finish("t1", &json!({}), None, true);
        assert_eq!(body["items"], json!([]));
        assert_eq!(body["hasMore"], true);
        let next = body["nextCursor"].as_str().unwrap();
        assert_eq!(decode_cursor(CursorKind::Export, "t1", next), Some(last));
    }
}
